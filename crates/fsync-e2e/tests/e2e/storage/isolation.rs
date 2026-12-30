//! One item that can't sync must not hold up the rest of a native space,
//! and must never look like a deletion on either side.
use super::*;
use crate::util::read;
use fsync_client::{Publication, Space, StorageStatus};
use fsync_e2e::TestDevice;
use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

struct Native {
    // Fields drop in order. Close the client before its server.
    space: Space,
    device: TestDevice,
    env: TestEnv,
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl Native {
    async fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options(&temp)).await;
        let person = env.person("isolation@example.org");
        let device = env.device(&person, "Drive", DeviceOpts::http_only()).await;
        device.sync.sign_in_plaintext().await.unwrap();
        let space = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        space.enable_native().await.unwrap();
        published(&env, &space).await;
        let root = disk_root(&temp, None)
            .join("spaces")
            .join(space.id().to_hex())
            .join("files");
        Self {
            space,
            device,
            env,
            root,
            _temp: temp,
        }
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn external(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.root.join(path)).ok()
    }

    async fn drive(&self, path: &str) -> Option<Vec<u8>> {
        read(&self.space, path).await
    }

    async fn scan(&self) -> StorageStatus {
        self.device.flush().await;
        let status = native_scan(&self.env, &self.space).await;
        self.device.flush().await;
        status
    }

    async fn published(&self) -> StorageStatus {
        self.device.flush().await;
        let status = published(&self.env, &self.space).await;
        self.device.flush().await;
        assert!(status.issues.is_empty() && status.issue_count == 0);
        status
    }

    fn rows(&self) -> u64 {
        self.env
            .server
            .server()
            .state()
            .pools
            .view_rows
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn paths(status: &StorageStatus) -> Vec<&str> {
    assert_eq!(status.issue_count, status.issues.len() as u64);
    assert!(status.issues.iter().all(|i| !i.reason.is_empty()));
    status.issues.iter().map(|i| i.path.as_str()).collect()
}

#[test]
fn bad_external_items_never_block_or_delete_their_neighbors() {
    run_local(async {
        let n = Native::start().await;
        for path in [
            "Old/inner.txt",
            "deleted.txt",
            "docs/linked.txt",
            "docs/renamed.txt",
            "docs/replaced.txt",
            "keep.txt",
            "locked/secret.txt",
            "private.txt",
        ] {
            n.write(path, path.as_bytes());
        }
        let before = n.published().await;

        // Every kind of unusable entry, most of them over tracked files.
        fs::remove_file(n.root.join("docs/replaced.txt")).unwrap();
        symlink("/etc/hostname", n.root.join("docs/replaced.txt")).unwrap();
        fs::hard_link(
            n.root.join("docs/linked.txt"),
            n.root.join("docs/second.txt"),
        )
        .unwrap();
        fs::rename(
            n.root.join("docs/renamed.txt"),
            n.root.join("docs/re\\named\n"),
        )
        .unwrap();
        fs::rename(n.root.join("Old"), n.root.join("O\\ld")).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(n.root.join("a.pipe"))
                .status()
                .unwrap()
                .success()
        );
        n.write("private.txt", b"changed but unreadable");
        for path in ["private.txt", "locked"] {
            fs::set_permissions(n.root.join(path), Permissions::from_mode(0o000)).unwrap();
        }
        // Ordinary changes on both sides, sorted before and after them.
        fs::remove_file(n.root.join("deleted.txt")).unwrap();
        n.write("a.txt", b"from the NAS");
        n.write("z/b.txt", b"from the NAS");
        put(&n.space, "/z/c.txt", b"from Drive").await;
        put(&n.space, "/keep.txt", b"edited in Drive").await;

        let expected = [
            "O\\ld",
            "a.pipe",
            "docs/linked.txt",
            "docs/re\\named\\n",
            "docs/replaced.txt",
            "docs/second.txt",
            "locked",
            "private.txt",
        ];
        for pass in 0..3 {
            let status = n.scan().await;
            assert_eq!(status.state, Publication::Failed, "{status:?}");
            assert_eq!(paths(&status), expected, "{status:?}");
            let denied = status.issues.iter().find(|i| i.path == "locked").unwrap();
            assert!(denied.reason.contains("permissions"), "{}", denied.reason);
            assert_eq!(status.published, before.published, "still the last one");
            assert_eq!(n.drive("/a.txt").await.unwrap(), b"from the NAS");
            assert_eq!(n.drive("/z/b.txt").await.unwrap(), b"from the NAS");
            assert_eq!(n.external("z/c.txt").unwrap(), b"from Drive");
            assert_eq!(n.external("keep.txt").unwrap(), b"edited in Drive");
            // A second scan confirms the one real deletion.
            assert_eq!(n.drive("/deleted.txt").await.is_some(), pass == 0);
            assert!(n.external("deleted.txt").is_none());
            for path in [
                "Old/inner.txt",
                "docs/linked.txt",
                "docs/renamed.txt",
                "docs/replaced.txt",
                "locked/secret.txt",
                "private.txt",
            ] {
                assert_eq!(
                    n.drive(&format!("/{path}")).await.unwrap(),
                    path.as_bytes(),
                    "{path} was treated as deleted"
                );
            }
        }
        assert!(!n.root.join("Old").exists() && !n.root.join("docs/renamed.txt").exists());

        // Trashing the parent in Drive can't take the uncertain items along.
        let docs = n.space.node("/docs").await.unwrap().unwrap();
        docs.delete().await.unwrap();
        for _ in 0..2 {
            n.scan().await;
            assert_eq!(n.external("docs/linked.txt").unwrap(), b"docs/linked.txt");
            assert!(n.root.join("docs/replaced.txt").is_symlink());
            assert_eq!(n.external("docs/re\\named\n").unwrap(), b"docs/renamed.txt");
        }
        docs.restore_from_trash().await.unwrap();

        // Repair each entry. Everything converges without a manual reset.
        for path in ["private.txt", "locked"] {
            let mode = if path == "locked" { 0o700 } else { 0o600 };
            fs::set_permissions(n.root.join(path), Permissions::from_mode(mode)).unwrap();
        }
        fs::remove_file(n.root.join("docs/replaced.txt")).unwrap();
        n.write("docs/replaced.txt", b"docs/replaced.txt");
        fs::remove_file(n.root.join("docs/second.txt")).unwrap();
        fs::remove_file(n.root.join("a.pipe")).unwrap();
        fs::rename(n.root.join("O\\ld"), n.root.join("Old")).unwrap();
        fs::rename(
            n.root.join("docs/re\\named\n"),
            n.root.join("docs/renamed.txt"),
        )
        .unwrap();
        n.published().await;
        assert_eq!(
            n.drive("/private.txt").await.unwrap(),
            b"changed but unreadable"
        );
        assert_eq!(n.drive("/Old/inner.txt").await.unwrap(), b"Old/inner.txt");
        for path in ["linked", "renamed", "replaced"] {
            let path = format!("docs/{path}.txt");
            assert_eq!(n.external(&path).unwrap(), path.as_bytes());
            assert_eq!(n.drive(&format!("/{path}")).await.unwrap(), path.as_bytes());
        }
    });
}

/// Neither documents nor shared folders exist on the volume, so a folder
/// with nothing else in it looks empty there and is easily cleaned up.
#[test]
fn a_folder_removed_outside_keeps_its_documents_and_shared_folders() {
    run_local(async {
        let n = Native::start().await;
        let external = [
            "Mixed/file.txt",
            "Mixed/old/deep.txt",
            "Plain/file.txt",
            "Team/file.txt",
            "Team/Shared/inside.txt",
        ];
        for path in external {
            n.write(path, path.as_bytes());
        }
        n.published().await;
        let documents = ["/Mixed/Plan", "/Notes/Weekly/Agenda", "/Odd/na\\me"];
        for path in documents {
            n.space.doc(path).await.unwrap();
        }
        n.device.flush().await;
        let shared = n.space.node("/Team/Shared").await.unwrap().unwrap();
        let options = crate::sharing::opts(
            "colleague@example.org",
            fsync_client::Role::Writer,
            true,
            fsync_client::Delivery::SelfDelivered,
        );
        shared.share(options).await.unwrap();
        n.published().await;
        assert!(!n.root.join("Team/Shared").exists());
        let mut kept = Vec::new();
        for path in documents.into_iter().chain([
            "/Mixed",
            "/Notes",
            "/Notes/Weekly",
            "/Odd",
            "/Team",
            "/Team/Shared",
        ]) {
            kept.push((path, n.space.node(path).await.unwrap().unwrap().id()));
        }
        for path in ["Mixed", "Notes", "Odd", "Plain", "Team"] {
            fs::remove_dir_all(n.root.join(path)).unwrap();
        }
        // The second scan confirms the deletions. Later ones change nothing.
        for pass in 0..4 {
            n.scan().await;
            for (path, id) in &kept {
                let node = n.space.node(path).await.unwrap().expect(path);
                assert_eq!(node.id(), *id, "{path} was replaced");
            }
            for path in ["/Mixed/file.txt", "/Mixed/old", "/Plain", "/Team/file.txt"] {
                let live = n.space.node(path).await.unwrap().is_some();
                assert_eq!(live, pass == 0, "{path}");
            }
        }
        n.published().await;
        for path in ["Mixed", "Notes/Weekly", "Odd", "Team"] {
            let count = fs::read_dir(n.root.join(path)).unwrap().count();
            assert_eq!(count, 0, "{path}");
        }
        assert!(!n.root.join("Plain").exists());
        // The restored folder still syncs both ways.
        n.write("Notes/Weekly/new.txt", b"from the NAS");
        put(&n.space, "/Notes/reply.txt", b"from Drive").await;
        n.published().await;
        assert_eq!(
            n.drive("/Notes/Weekly/new.txt").await.unwrap(),
            b"from the NAS"
        );
        assert_eq!(n.external("Notes/reply.txt").unwrap(), b"from Drive");

        // A folder that is deleted in Drive leaves the volume as before.
        let notes = n.space.node("/Notes").await.unwrap().unwrap();
        notes.delete().await.unwrap();
        n.published().await;
        assert!(!n.root.join("Notes").exists());
    });
}

/// A rename on the volume takes the hidden items along.
#[test]
fn a_renamed_folder_keeps_its_hidden_items() {
    run_local(async {
        let n = Native::start().await;
        for path in ["/In/Notes/Agenda", "/In/na\\me"] {
            n.space.doc(path).await.unwrap();
        }
        put(&n.space, "/In/file.txt", b"contents").await;
        n.published().await;
        let folder = n.space.node("/In/Notes").await.unwrap().unwrap().id();
        fs::rename(n.root.join("In"), n.root.join("Out")).unwrap();
        n.published().await;
        fs::remove_dir_all(n.root.join("Out")).unwrap();
        for _ in 0..3 {
            n.scan().await;
        }
        n.published().await;
        for path in ["/Out/Notes/Agenda", "/Out/na\\me"] {
            assert!(n.space.node(path).await.unwrap().is_some(), "{path}");
        }
        let after = n.space.node("/Out/Notes").await.unwrap().unwrap().id();
        assert_eq!(after, folder);
        assert!(n.space.node("/Out/file.txt").await.unwrap().is_none());
        assert!(n.root.join("Out/Notes").is_dir());
    });
}

#[test]
fn a_file_that_never_holds_still_only_delays_itself() {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    run_local(async {
        let n = Native::start().await;
        n.write("a.log", b"first line\n");
        n.write("gone.txt", b"to delete");
        n.published().await;
        // Large enough that some of it is always appended during a read.
        n.write("a.log", &data("log", 24_000_000));
        fs::remove_file(n.root.join("gone.txt")).unwrap();
        n.write("b.txt", b"from the NAS");
        put(&n.space, "/c.txt", b"from Drive").await;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let mut log = fs::OpenOptions::new()
                .append(true)
                .open(n.root.join("a.log"))
                .unwrap();
            let stop = stop.clone();
            move || {
                while !stop.load(Relaxed) {
                    log.write_all(b"another line\n").unwrap();
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            }
        });
        for pass in 0..2 {
            let status = n.scan().await;
            // It may well finish by itself, so this isn't a failure.
            assert_eq!(status.state, Publication::Pending, "{status:?}");
            assert_eq!(paths(&status), ["a.log"]);
            assert_eq!(n.drive("/b.txt").await.unwrap(), b"from the NAS");
            assert_eq!(n.external("c.txt").unwrap(), b"from Drive");
            assert_eq!(n.drive("/a.log").await.unwrap(), b"first line\n");
            assert_eq!(n.drive("/gone.txt").await.is_some(), pass == 0);
        }
        stop.store(true, Relaxed);
        writer.join().unwrap();
        n.published().await;
        assert!(n.drive("/a.log").await == n.external("a.log"));
    });
}

/// Give an item to an unrelated account, as another NAS client would. This
/// needs the subordinate IDs that rootless containers use.
fn give_away(path: &std::path::Path) -> bool {
    std::process::Command::new("unshare")
        .args(["--map-auto", "--map-root-user", "chown", "1:1"])
        .arg(path)
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn an_item_sync_cannot_replace_only_holds_up_itself() {
    run_local(async {
        let n = Native::start().await;
        for path in ["Team/seen.txt", "a.sh", "gone.txt", "old.txt", "plan.txt"] {
            n.write(path, path.as_bytes());
        }
        n.published().await;
        // Another NAS user adds or takes over files after the import.
        let script = n.root.join("a.sh");
        fs::set_permissions(&script, Permissions::from_mode(0o4755)).unwrap();
        let foreign = give_away(&n.root.join("plan.txt"));
        if foreign {
            let team = n.root.join("Team");
            assert!(give_away(&team));
            let status = std::process::Command::new("unshare")
                .args(["--map-auto", "--map-root-user", "chmod", "2777"])
                .arg(&team)
                .status();
            assert!(status.unwrap().success());
        } else {
            eprintln!("skipped foreign owners: no subordinate user IDs");
        }
        let mut before = n.published().await;

        put(&n.space, "/a.sh", b"edited in Drive").await;
        put(&n.space, "/z.txt", b"from Drive").await;
        let old = n.space.node("/old.txt").await.unwrap().unwrap();
        old.rename("new.txt").await.unwrap();
        let gone = n.space.node("/gone.txt").await.unwrap().unwrap();
        gone.delete().await.unwrap();
        let mut expected = vec!["a.sh"];
        if foreign {
            put(&n.space, "/plan.txt", b"edited in Drive").await;
            // Its setgid bit asks for a group which Sync can't give.
            put(&n.space, "/Team/New/deep.txt", b"from Drive").await;
            expected = vec!["Team/New", "a.sh", "plan.txt"];
        }
        for pass in 0..3 {
            n.write("nas.txt", format!("pass {pass}").as_bytes());
            let status = n.scan().await;
            assert_eq!(status.state, Publication::Failed, "{status:?}");
            assert_eq!(paths(&status), expected, "{status:?}");
            for issue in &status.issues {
                let want = if issue.path == "a.sh" {
                    "keep its permissions"
                } else {
                    "owner or group"
                };
                assert!(issue.reason.contains(want), "{issue:?}");
            }
            assert_eq!(status.published, before.published, "still the last one");
            assert_eq!(n.external("z.txt").unwrap(), b"from Drive");
            assert_eq!(n.external("new.txt").unwrap(), b"old.txt");
            assert!(n.external("old.txt").is_none() && n.external("gone.txt").is_none());
            assert_eq!(
                n.drive("/nas.txt").await.unwrap(),
                format!("pass {pass}").as_bytes()
            );
            // The original stays as it was, and so does the edit in Drive.
            assert_eq!(n.external("a.sh").unwrap(), b"a.sh");
            assert_eq!(n.drive("/a.sh").await.unwrap(), b"edited in Drive");
            assert_eq!(
                fs::metadata(&script).unwrap().permissions().mode() & 0o7777,
                0o4755
            );
            if foreign {
                assert_eq!(n.external("plan.txt").unwrap(), b"plan.txt");
                assert!(!n.root.join("Team/New").exists());
            }
            let work = n.root.with_file_name("publication");
            assert_eq!(fs::read_dir(work).unwrap().count(), 0, "staging is empty");
        }

        // The host corrects the access. Nothing else is needed.
        fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
        if foreign {
            for path in ["plan.txt", "Team"] {
                let status = std::process::Command::new("unshare")
                    .args(["--map-auto", "--map-root-user", "chown", "0:0"])
                    .arg(n.root.join(path))
                    .status();
                assert!(status.unwrap().success());
            }
        }
        n.scan().await;
        before = n.published().await;
        assert_eq!(before.published, Some(before.head));
        assert_eq!(n.external("a.sh").unwrap(), b"edited in Drive");
        if foreign {
            assert_eq!(n.external("plan.txt").unwrap(), b"edited in Drive");
            assert_eq!(n.external("Team/New/deep.txt").unwrap(), b"from Drive");
        }
    });
}

#[test]
fn names_the_volume_cannot_hold_leave_every_copy_in_place() {
    run_local(async {
        let n = Native::start().await;
        for path in ["Folder/inside.txt", "moves.txt", "stays.txt"] {
            put(&n.space, &format!("/{path}"), path.as_bytes()).await;
        }
        n.published().await;
        // Any editor can do this. It used to block everyone else.
        put(&n.space, "/ba\\d.txt", b"no external name").await;
        put(&n.space, "/nested/ba\\d/deep.txt", b"no external name").await;
        let file = n.space.node("/moves.txt").await.unwrap().unwrap();
        file.rename("mo\\ves.txt").await.unwrap();
        let folder = n.space.node("/Folder").await.unwrap().unwrap();
        folder.rename("Fol\\der").await.unwrap();
        // The occupied name belongs to a document, which is no NAS file.
        n.space.doc("/Notes").await.unwrap();
        n.write("Notes", b"outside file with the same name");
        put(&n.space, "/z.txt", b"from Drive").await;
        n.write("y.txt", b"from the NAS");
        for _ in 0..2 {
            let status = n.scan().await;
            assert_eq!(status.state, Publication::Failed);
            assert_eq!(
                paths(&status),
                [
                    "Fol\\der",
                    "Notes",
                    "ba\\d.txt",
                    "mo\\ves.txt",
                    "nested/ba\\d"
                ]
            );
            assert_eq!(n.external("z.txt").unwrap(), b"from Drive");
            assert_eq!(n.drive("/y.txt").await.unwrap(), b"from the NAS");
            for path in ["Folder/inside.txt", "moves.txt", "stays.txt"] {
                assert_eq!(n.external(path).unwrap(), path.as_bytes());
            }
            assert_eq!(
                n.external("Notes").unwrap(),
                b"outside file with the same name"
            );
        }
        // Nothing changed, so a known problem costs no more than a listing.
        let rows = n.rows();
        assert_eq!(n.scan().await.issue_count, 5);
        assert_eq!(n.rows(), rows);

        file.rename("moved.txt").await.unwrap();
        folder.rename("Renamed").await.unwrap();
        for path in ["/ba\\d.txt", "/nested/ba\\d"] {
            let node = n.space.node(path).await.unwrap().unwrap();
            node.rename("good").await.unwrap();
        }
        fs::rename(n.root.join("Notes"), n.root.join("Notes.txt")).unwrap();
        n.published().await;
        assert_eq!(n.external("moved.txt").unwrap(), b"moves.txt");
        assert_eq!(
            n.external("Renamed/inside.txt").unwrap(),
            b"Folder/inside.txt"
        );
        assert_eq!(
            n.external("nested/good/deep.txt").unwrap(),
            b"no external name"
        );
        assert!(!n.root.join("moves.txt").exists() && !n.root.join("Folder").exists());
        assert_eq!(
            n.drive("/Notes.txt").await.unwrap(),
            b"outside file with the same name"
        );
    });
}

#[test]
fn duplicate_names_from_offline_edits_only_block_that_name() {
    run_local(async {
        let n = Native::start().await;
        put(&n.space, "/same.txt", b"original").await;
        n.published().await;
        let original = n.space.node("/same.txt").await.unwrap().unwrap();
        original.rename("first.txt").await.unwrap();
        n.published().await;
        let person = n.env.person("isolation@example.org");
        let peer = n.env.device(&person, "Peer", DeviceOpts::http_only()).await;
        peer.sync.sign_in_plaintext().await.unwrap();
        let other = peer
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        peer.flush().await;
        peer.net.set_offline(true);
        let duplicate = put(&other, "/same.txt", b"written offline").await;
        original.rename("same.txt").await.unwrap();
        n.device.flush().await;
        peer.net.set_offline(false);
        peer.flush().await;
        n.write("z.txt", b"from the NAS");
        for _ in 0..2 {
            let status = n.scan().await;
            assert_eq!(paths(&status), ["same.txt"]);
            assert_eq!(n.drive("/z.txt").await.unwrap(), b"from the NAS");
            // The tracked item has no new copy yet, so this one remains.
            assert_eq!(n.external("first.txt").unwrap(), b"original");
        }
        duplicate.rename("other.txt").await.unwrap();
        peer.flush().await;
        n.published().await;
        assert_eq!(n.external("same.txt").unwrap(), b"original");
        assert_eq!(n.external("other.txt").unwrap(), b"written offline");
        assert!(n.external("first.txt").is_none());
    });
}

#[test]
fn constant_temporary_files_cannot_starve_edits_and_deletions() {
    run_local(async {
        let n = Native::start().await;
        n.write("Reports/gone.txt", b"to delete");
        n.write("tmp-0", b"scratch");
        let start = n.published().await;
        fs::remove_file(n.root.join("Reports/gone.txt")).unwrap();
        for i in 1..=6 {
            fs::remove_file(n.root.join(format!("tmp-{}", i - 1))).unwrap();
            n.write(&format!("tmp-{i}"), b"scratch");
            let edit = format!("edit {i}");
            put(&n.space, "/Reports/plan.txt", edit.as_bytes()).await;
            let status = n.scan().await;
            assert_eq!(n.external("Reports/plan.txt").unwrap(), edit.as_bytes());
            assert_eq!(n.drive("/Reports/gone.txt").await.is_some(), i == 1);
            // The last complete publication stays on record, and the most
            // recent temporary file is still waiting for its second scan.
            assert_eq!(status.published, start.published);
            assert_eq!(status.state, Publication::Pending);
            assert!(status.reason.is_none() && status.issues.is_empty());
            assert!(
                n.space
                    .node(&format!("/tmp-{}", i - 1))
                    .await
                    .unwrap()
                    .is_some()
            );
            if i > 1 {
                assert!(
                    n.space
                        .node(&format!("/tmp-{}", i - 2))
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
        n.published().await;
        assert!(n.space.node("/tmp-5").await.unwrap().is_none());
        assert!(n.space.node("/tmp-6").await.unwrap().is_some());
    });
}

#[test]
fn renamed_folders_keep_changes_made_inside_them() {
    run_local(async {
        let n = Native::start().await;
        for name in ["edited", "gone", "renamed", "replaced"] {
            n.write(&format!("in/deep/{name}"), name.as_bytes());
        }
        n.published().await;
        let mut ids = Vec::new();
        for name in ["edited", "renamed", "replaced"] {
            let node = n.space.node(&format!("/in/deep/{name}")).await.unwrap();
            ids.push(node.unwrap().id());
        }
        // All of this happens between two scans.
        fs::rename(n.root.join("in"), n.root.join("out")).unwrap();
        fs::rename(n.root.join("out/deep"), n.root.join("out/low")).unwrap();
        fs::remove_file(n.root.join("out/low/gone")).unwrap();
        fs::rename(n.root.join("out/low/renamed"), n.root.join("out/moved")).unwrap();
        n.write("out/low/edited", b"edited again");
        n.write("other", b"saved by replacing the file");
        fs::rename(n.root.join("other"), n.root.join("out/low/replaced")).unwrap();
        n.scan().await;
        n.published().await;
        for (path, id) in ["low/edited", "moved", "low/replaced"].iter().zip(ids) {
            let node = n.space.node(&format!("/out/{path}")).await.unwrap();
            assert_eq!(node.expect(path).id(), id, "{path} keeps its history");
        }
        assert_eq!(n.drive("/out/low/edited").await.unwrap(), b"edited again");
        assert_eq!(
            n.drive("/out/low/replaced").await.unwrap(),
            b"saved by replacing the file"
        );
        assert_eq!(n.space.list("/out/low").await.unwrap().len(), 2);
        assert_eq!(n.space.list("/out").await.unwrap().len(), 2);
        assert_eq!(fs::read_dir(n.root.join("out/low")).unwrap().count(), 2);
        assert_eq!(fs::read_dir(n.root.join("out")).unwrap().count(), 2);
    });
}

#[test]
fn an_import_waits_for_a_checkpoint_from_another_device() {
    use fsync_server::{domain::spaces::LEASE_MS, store::run_write, store::tables};
    run_local(async {
        let n = Native::start().await;
        for i in 0..3 {
            n.write(&format!("{i}/a.txt"), b"imported");
        }
        let st = n.env.server.server().state().clone();
        let space = n.space.id().0;
        let row = tables::LeaseRow {
            lease_id: "test".into(),
            account_id: [7; 32],
            device_id: [7; 16],
            // The scan below first moves the clock by this much.
            expires_ms: st.now_ms() + 11_000 + LEASE_MS,
        };
        run_write(st.meta.clone(), move |tx| {
            tables::lease::T.put(tx, &tables::lease::key(&space), &row)
        })
        .await
        .unwrap();
        published(&n.env, &n.space).await;
        n.device.flush().await;
        assert_eq!(n.drive("/2/a.txt").await.unwrap(), b"imported");
    });
}

#[test]
fn imports_renames_and_deletions_read_a_linear_number_of_rows() {
    run_local(async {
        let mut costs = Vec::new();
        for folders in [10, 40] {
            let n = Native::start().await;
            // One group per folder, one large file and one edit per folder.
            for i in 0..folders {
                for name in ["a", "b", "c"] {
                    n.write(&format!("in/{i}/{name}"), format!("{i}/{name}").as_bytes());
                }
            }
            let items = folders as u64 * 4 + 1;
            let mut rows = Vec::new();
            let mut last = n.rows();
            let mut took = || {
                let now = n.rows();
                rows.push((now - last) as f64 / items as f64);
                last = now;
            };
            n.published().await;
            took();
            for i in 0..folders {
                n.write(&format!("in/{i}/a"), b"edited");
            }
            n.published().await;
            took();
            for i in 0..folders {
                let folder = |name: &str| n.root.join(name).join(i.to_string());
                fs::create_dir_all(n.root.join("out")).unwrap();
                fs::rename(folder("in"), folder("out")).unwrap();
                fs::rename(folder("out").join("b"), folder("out").join("d")).unwrap();
            }
            let node = n.space.node("/in/7/b").await.unwrap().unwrap().id();
            n.published().await;
            took();
            assert_eq!(
                n.space.node("/out/7/d").await.unwrap().unwrap().id(),
                node,
                "history follows a rename"
            );
            fs::remove_dir_all(n.root.join("out")).unwrap();
            n.scan().await;
            n.published().await;
            took();
            assert_eq!(n.space.list("/").await.unwrap().len(), 1);
            costs.push(rows);
        }
        eprintln!("rows per item for import, edit, rename, delete: {costs:?}");
        for (small, large) in costs[0].iter().zip(&costs[1]) {
            assert!(*large < 4. && *large < small * 1.5 + 0.1, "{costs:?}");
        }
    });
}
