//! One item that can't sync must not hold up the rest of a native space,
//! and must never look like a deletion on either side.
use super::*;
use crate::util::read;
use fsync_client::{Publication, Space, StorageStatus};
use fsync_e2e::TestDevice;
use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

pub(super) struct Native {
    // Fields drop in order. Close the client before its server.
    pub space: Space,
    pub device: TestDevice,
    pub env: TestEnv,
    pub root: PathBuf,
    _temp: tempfile::TempDir,
    pub(super) mount: Option<Mounted>,
}

impl Native {
    pub async fn start() -> Self {
        Self::start_on(None).await
    }

    pub async fn start_on(mount: Option<Mounted>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options_on(&temp, mount.as_ref())).await;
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
        let root = disk_root(&temp, mount.as_ref())
            .join("spaces")
            .join(space.id().to_hex())
            .join("files");
        Self {
            space,
            device,
            env,
            root,
            _temp: temp,
            mount,
        }
    }

    /// A reviewed import of a prepared mount, with its staging directory
    /// inside the shared folder.
    async fn imported() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let (_, env, device, space, source) = import_review::offered(&temp).await;
        let plan = space.review_native().await.unwrap();
        space.adopt_native(plan).await.unwrap();
        published(&env, &space).await;
        Self {
            space,
            device,
            env,
            root: source.root,
            _temp: temp,
            mount: None,
        }
    }

    /// Change the owner's quota to what is used now and `more`.
    async fn quota(&self, more: u64) {
        let used = self.device.sync.usage().await.unwrap().account.used;
        let owner = self.device.account().0;
        self.env.server.set_account_quota(owner, used + more).await;
    }

    /// Identifies the writer's local replica, which a damaged queue replaces.
    fn replica(&self) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let writers = self
            .env
            .server
            .server()
            .state()
            .cfg
            .data_dir
            .join("native-replicas")
            .join(self.space.id().to_hex());
        let mut dirs = fs::read_dir(writers).unwrap();
        let ino = dirs.next().unwrap().unwrap().metadata().unwrap().ino();
        assert!(dirs.next().is_none(), "left over replica");
        ino
    }

    fn staging(&self) -> Vec<String> {
        let mount = self.root.join(".sync-staging");
        let dir = if mount.exists() {
            mount
        } else {
            self.root.with_file_name("publication")
        };
        let names = fs::read_dir(dir).unwrap();
        names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "space.id")
            .collect()
    }

    pub fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    pub fn external(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.root.join(path)).ok()
    }

    pub async fn drive(&self, path: &str) -> Option<Vec<u8>> {
        read(&self.space, path).await
    }

    pub async fn scan(&self) -> StorageStatus {
        self.device.flush().await;
        let status = native_scan(&self.env, &self.space).await;
        self.device.flush().await;
        status
    }

    pub async fn published(&self) -> StorageStatus {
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

pub(super) fn paths(status: &StorageStatus) -> Vec<&str> {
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
    run_local(async { irreplaceable(Native::start().await).await });
}

#[test]
fn an_item_sync_cannot_replace_only_holds_up_itself_in_an_import() {
    run_local(async { irreplaceable(Native::imported().await).await });
}

async fn irreplaceable(n: Native) {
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
        check_native_rows(&n.env, n.space.id(), 0).await;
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
        assert!(n.staging().is_empty(), "{:?}", n.staging());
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
}

#[test]
fn an_oversized_file_does_not_hold_up_smaller_changes() {
    run_local(async { oversized(Native::start().await).await });
}

#[test]
fn an_oversized_file_does_not_hold_up_smaller_changes_in_an_import() {
    run_local(async { oversized(Native::imported().await).await });
}

async fn oversized(n: Native) {
    for path in ["edit.txt", "gone.txt", "old.txt", "trash.txt"] {
        n.write(path, path.as_bytes());
    }
    let before = n.published().await;
    let large = data("larger than the quota", 3_000_000);
    n.quota(400_000).await;
    n.write("a-large.bin", &large);
    n.write("edit.txt", b"edited on the NAS");
    // The first group fits. The second has a member which doesn't.
    for (folder, size) in [("b", 100), ("c", 900_000)] {
        n.write(&format!("{folder}/1.txt"), folder.as_bytes());
        n.write(&format!("{folder}/2.bin"), &data(folder, size));
        n.write(&format!("{folder}/3.txt"), b"small");
    }
    fs::remove_file(n.root.join("gone.txt")).unwrap();
    let old = n.space.node("/old.txt").await.unwrap().unwrap();
    old.rename("new.txt").await.unwrap();
    let trash = n.space.node("/trash.txt").await.unwrap().unwrap();
    trash.delete().await.unwrap();
    let replica = n.replica();
    for pass in 0..3 {
        let status = n.scan().await;
        assert_eq!(status.state, Publication::Failed, "{status:?}");
        assert_eq!(paths(&status), ["a-large.bin", "c/2.bin"], "{status:?}");
        assert!(status.issues.iter().all(|i| i.reason.contains("quota")));
        assert_eq!(status.published, before.published, "still the last one");
        assert_eq!(n.external("new.txt").unwrap(), b"old.txt");
        assert!(n.external("old.txt").is_none() && n.external("trash.txt").is_none());
        assert_eq!(n.drive("/gone.txt").await.is_some(), pass == 0);
        assert!(n.external("gone.txt").is_none());
        assert_eq!(n.drive("/edit.txt").await.unwrap(), b"edited on the NAS");
        for path in ["b/1.txt", "b/2.bin", "b/3.txt", "c/1.txt", "c/3.txt"] {
            assert_eq!(n.drive(&format!("/{path}")).await, n.external(path));
        }
        for path in ["/a-large.bin", "/c/2.bin"] {
            assert!(n.space.node(path).await.unwrap().is_none(), "{path}");
        }
        assert!(n.external("a-large.bin").unwrap() == large);
        assert_eq!(n.replica(), replica, "the replica was built again");
    }
    n.quota(1 << 30).await;
    n.published().await;
    assert!(n.drive("/a-large.bin").await.unwrap() == large);
    assert!(n.drive("/c/2.bin").await == n.external("c/2.bin"));
}

#[test]
fn a_refused_edit_does_not_guess_the_quota_for_later_files() {
    run_local(async {
        let n = Native::start().await;
        n.write("a.bin", &data("old", 18 << 20));
        n.published().await;
        n.quota(12 << 20).await;
        n.write("a.bin", &data("rewritten", 18 << 20));
        let fits = data("new file", 10 << 20);
        n.write("b.bin", &fits);
        let status = n.scan().await;
        assert_eq!(paths(&status), ["a.bin"]);
        assert!(n.drive("/b.bin").await.as_ref() == Some(&fits));
    });
}

#[test]
fn a_nearly_full_quota_skips_small_photos_but_allows_smaller_files_and_deletions() {
    check_nearly_full_quota(100 << 10, 1);
}

#[test]
fn a_nearly_full_quota_may_fit_the_raw_photo_but_not_its_container() {
    check_nearly_full_quota(202 << 10, 2);
}

fn check_nearly_full_quota(room: u64, max_checks: u64) {
    run_local(async {
        let n = Native::start().await;
        n.write("gone", b"before");
        n.published().await;
        n.quota(room).await;
        fs::remove_file(n.root.join("gone")).unwrap();
        let count = 1_000;
        for i in 0..count {
            fs::File::create(n.root.join(format!("{i:04}.jpg")))
                .unwrap()
                .set_len(200 << 10)
                .unwrap();
        }
        n.write("tiny", b"hello");
        for scan in 1..=2 {
            let checks = || {
                n.env
                    .server
                    .server()
                    .state()
                    .pools
                    .import_checks
                    .load(std::sync::atomic::Ordering::Relaxed)
            };
            let before = checks();
            let status = n.scan().await;
            assert_eq!(status.issue_count, count);
            let spent = checks() - before;
            assert!(
                (1..=max_checks).contains(&spent),
                "{spent} quota checks on scan {scan}"
            );
            assert_eq!(n.drive("/tiny").await.unwrap(), b"hello");
            assert_eq!(n.drive("/gone").await.is_some(), scan == 1);
        }

        // The refusal lasts only for this scan. Leave just one waiting
        // file and raise the quota without changing the file itself.
        for i in 1..count {
            fs::remove_file(n.root.join(format!("{i:04}.jpg"))).unwrap();
        }
        n.quota(1 << 20).await;
        n.published().await;
        assert_eq!(n.drive("/0000.jpg").await.unwrap().len(), 200 << 10);
    });
}

#[test]
fn a_full_quota_is_checked_once_for_a_thousand_new_files() {
    run_local(async {
        let n = Native::start().await;
        n.quota(0).await;
        for i in 0..1000 {
            fs::File::create(n.root.join(format!("{i:04}.bin")))
                .unwrap()
                .set_len((2 << 20) - i)
                .unwrap();
        }
        let checks = || {
            n.env
                .server
                .server()
                .state()
                .pools
                .import_checks
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = checks();
        let status = n.scan().await;
        assert_eq!(status.issue_count, 1000);
        assert_eq!(checks() - before, 1);
    });
}

/// Every import waits here. No copy may win over another in the meantime,
/// and a file seen again is not one that was missing twice in a row.
#[test]
fn a_full_quota_keeps_competing_edits_and_restarts_confirmations() {
    run_local(async {
        let n = Native::start().await;
        for path in ["both.txt", "flaky.txt", "gone.txt", "same.txt"] {
            n.write(path, path.as_bytes());
        }
        n.write("dir/inner.txt", b"inner");
        n.published().await;
        put(&n.space, "/both.txt", b"edited in Drive").await;
        put(&n.space, "/created.txt", b"created in Drive").await;
        n.device.flush().await;
        n.write("both.txt", b"edited on the NAS");
        n.write("created.txt", b"created on the NAS");
        n.write("same.txt", b"only edited on the NAS");
        n.write("dir/new.txt", b"new on the NAS");
        for path in ["flaky.txt", "gone.txt"] {
            fs::remove_file(n.root.join(path)).unwrap();
        }
        n.quota(0).await;
        let dir = n.space.node("/dir").await.unwrap().unwrap();
        dir.rename("moved").await.unwrap();
        let waiting = ["both.txt", "created.txt", "dir/new.txt", "same.txt"];
        let untouched = async |flaky: bool| {
            assert_eq!(n.external("both.txt").unwrap(), b"edited on the NAS");
            assert_eq!(n.drive("/both.txt").await.unwrap(), b"edited in Drive");
            assert_eq!(n.external("created.txt").unwrap(), b"created on the NAS");
            assert_eq!(n.drive("/created.txt").await.unwrap(), b"created in Drive");
            assert_eq!(n.external("same.txt").unwrap(), b"only edited on the NAS");
            assert_eq!(n.drive("/same.txt").await.unwrap(), b"same.txt");
            assert_eq!(n.external("dir/new.txt").unwrap(), b"new on the NAS");
            assert_eq!(n.external("moved/inner.txt").unwrap(), b"inner");
            assert_eq!(n.drive("/flaky.txt").await.is_some(), flaky);
        };
        let status = n.scan().await;
        assert_eq!(paths(&status), waiting, "{status:?}");
        untouched(true).await;
        assert!(n.drive("/gone.txt").await.is_some());

        n.write("flaky.txt", b"back with other content");
        let status = n.scan().await;
        assert_eq!(status.issue_count, 5, "{status:?}");
        untouched(true).await;
        assert!(n.drive("/gone.txt").await.is_none(), "second scan");

        fs::remove_file(n.root.join("flaky.txt")).unwrap();
        for flaky in [true, false] {
            let status = n.scan().await;
            assert_eq!(paths(&status), waiting, "{status:?}");
            untouched(flaky).await;
        }

        n.quota(1 << 30).await;
        n.scan().await;
        n.published().await;
        assert_eq!(
            n.drive("/same.txt").await.unwrap(),
            b"only edited on the NAS"
        );
        let both = n.space.node("/both.txt").await.unwrap().unwrap();
        let mut versions = Vec::new();
        for head in both.conflicts().await.unwrap() {
            versions.push(both.at(head.id).await.unwrap().read_all().await.unwrap());
        }
        versions.sort();
        assert_eq!(
            versions,
            [b"edited in Drive".to_vec(), b"edited on the NAS".to_vec()]
        );
        let mut found = Vec::new();
        for entry in fs::read_dir(&n.root).unwrap() {
            found.extend(fs::read(entry.unwrap().path()));
        }
        for copy in ["created in Drive", "created on the NAS"] {
            assert!(found.iter().any(|b| b == copy.as_bytes()), "lost: {copy}");
        }
        assert_eq!(n.drive("/dir/new.txt").await.unwrap(), b"new on the NAS");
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
fn an_interrupted_export_follows_its_renamed_parent() {
    run_local(async { moved_while_stopped(true).await });
}

#[test]
fn an_interrupted_export_follows_its_renamed_file() {
    run_local(async { moved_while_stopped(false).await });
}

async fn moved_while_stopped(parent: bool) {
    let n = Native::start_on(test_mount()).await;
    for existing in [false, true] {
        // The same bytes also occur elsewhere. Only a file identity or a
        // known parent may establish which path has the pending write.
        let dir = if existing { "edit" } else { "new" };
        let name = format!("{dir}/note");
        let path = format!("/{name}");
        n.write(&format!("{dir}/keep"), b"existing child");
        if existing {
            n.write(&name, b"original");
        }
        n.published().await;
        let file = put(&n.space, &path, b"intermediate").await;
        n.device.flush().await;
        let (landed, lose_reply) = n.env.server.pause_native_write(n.space.id().0);
        let stop = async {
            tokio::time::timeout(std::time::Duration::from_secs(15), landed)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(n.external(&name).unwrap(), b"intermediate");
            drop(lose_reply);
        };
        tokio::join!(native_scan(&n.env, &n.space), stop);
        let dest = if parent {
            fs::rename(n.root.join(dir), n.root.join(format!("moved-{dir}"))).unwrap();
            format!("moved-{dir}/note")
        } else {
            let new = format!("{dir}/renamed");
            fs::rename(n.root.join(&name), n.root.join(&new)).unwrap();
            new
        };
        let other = format!("also-{dir}.txt");
        n.write(&other, b"intermediate");
        put(&n.space, &path, b"latest").await;
        n.published().await;
        let moved = n.space.node(&format!("/{dest}")).await.unwrap().unwrap();
        assert_eq!(moved.id(), file.id(), "{dest} retains its history");
        assert_eq!(moved.conflicts().await.unwrap().len(), 1);
        assert_eq!(n.external(&dest).unwrap(), b"latest");
        assert!(n.space.node(&path).await.unwrap().is_none());
        assert_eq!(
            n.drive(&format!("/{other}")).await.unwrap(),
            b"intermediate"
        );
        let folder = if parent {
            format!("/moved-{dir}")
        } else {
            format!("/{dir}")
        };
        assert_eq!(n.space.list(&folder).await.unwrap().len(), 2);
    }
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

/// A multipart upload can charge the account one group at a time. An
/// oversized external file must not drain the quota on every scan.
#[test]
fn oversized_multipart_import_leaves_room_for_other_writes() {
    run_local(async {
        let n = Native::start().await;
        let large = data("multipart", 40 << 20);
        n.quota(20 << 20).await;
        let before = n.device.sync.usage().await.unwrap().account;
        n.write("a-large.bin", &large);
        for _ in 0..3 {
            let status = n.scan().await;
            assert_eq!(paths(&status), ["a-large.bin"], "{status:?}");
            assert!(status.issues[0].reason.contains("quota"));
            let after = n.device.sync.usage().await.unwrap().account;
            assert!(
                after.used <= before.used + 65536,
                "charged {} bytes",
                after.used.saturating_sub(before.used)
            );
            assert_eq!(after.reserved, before.reserved);
        }

        let small = data("smaller", 5 << 20);
        n.write("b-small.bin", &small);
        let status = n.scan().await;
        assert_eq!(paths(&status), ["a-large.bin"], "{status:?}");
        assert!(n.drive("/b-small.bin").await.unwrap() == small);
        let from_drive = data("from drive", 5 << 20);
        put(&n.space, "/c-drive.bin", &from_drive).await;
        n.device.flush().await;
        n.scan().await;
        assert!(n.external("c-drive.bin").unwrap() == from_drive);

        n.quota(64 << 20).await;
        n.published().await;
        assert!(n.drive("/a-large.bin").await.unwrap() == large);
    });
}

/// A second writer has reserved some of the remaining bytes. Those
/// bytes are committed to the upload even before its first chunk lands.
#[test]
fn import_counts_pending_uploads_against_quota() {
    use fsync_e2e::{Matcher, calls};
    run_local(async {
        let n = Native::start().await;
        let mut gate = n.device.net.hold(Matcher::call(calls::CHUNKS_PUT));
        let upload = async {
            put(&n.space, "/drive.bin", &data("other writer", 3 << 20)).await;
            n.device.flush().await;
        };
        let while_reserved = async {
            gate.arrived().await;
            let before = n.device.sync.usage().await.unwrap().account;
            assert!(before.reserved > 0);
            let bytes = data("fits without reservations", 12 << 20);
            n.quota(bytes.len() as u64 + before.reserved / 2).await;
            n.write("external.bin", &bytes);
            let status = native_scan(&n.env, &n.space).await;
            assert_eq!(paths(&status), ["external.bin"], "{status:?}");
            assert!(status.issues[0].reason.contains("quota"));
            let after = n.device.sync.usage().await.unwrap().account;
            assert!(after.used <= before.used + 65536);
            assert_eq!(after.reserved, before.reserved);
            gate.release();
        };
        tokio::join!(upload, while_reserved);
        n.quota(16 << 20).await;
        n.published().await;
        assert!(
            n.drive("/external.bin").await.unwrap() == data("fits without reservations", 12 << 20)
        );
    });
}

/// Containers have headers and the manifest also needs a reservation.
/// A raw file that exactly fills the quota must not leave a charged prefix.
#[test]
fn native_quota_includes_the_manifest_before_sending_the_first_group() {
    run_local(async {
        let n = Native::start().await;
        let size = 15 << 20;
        n.quota(size).await;
        let before = n.device.sync.usage().await.unwrap().account;
        n.write("exact.bin", &data("exact fit", size as usize));
        let status = n.scan().await;
        assert_eq!(paths(&status), ["exact.bin"], "{status:?}");
        assert!(status.issues[0].reason.contains("quota"));
        let after = n.device.sync.usage().await.unwrap().account;
        assert!(
            after.used <= before.used + 65536,
            "charged {} bytes",
            after.used.saturating_sub(before.used)
        );
        assert_eq!(after.reserved, before.reserved);
        n.quota(size + (1 << 20)).await;
        n.published().await;
        assert!(n.drive("/exact.bin").await.unwrap() == data("exact fit", size as usize));
    });
}

/// Replacing one byte should reuse the unchanged chunks, even when the
/// remaining quota wouldn't allow a second copy of the entire file.
#[test]
fn native_quota_allows_an_edit_that_reuses_large_file_chunks() {
    run_local(async {
        let n = Native::start().await;
        let mut bytes = data("reused on edit", 18 << 20);
        n.write("large.bin", &bytes);
        n.published().await;
        n.quota(7 << 20).await;
        bytes[532] ^= 1;
        n.write("large.bin", &bytes);
        let status = n.scan().await;
        assert!(status.issues.is_empty(), "{status:?}");
        assert!(n.drive("/large.bin").await.unwrap() == bytes);
    });
}

#[test]
fn external_type_replacements_wait_for_two_complete_scans() {
    run_local(async {
        let n = Native::start().await;
        n.write("ToFolder", b"original");
        n.write("ToFile/old/item", b"nested");
        n.published().await;
        let file = n.space.node("/ToFolder").await.unwrap().unwrap().id();
        let folder = n.space.node("/ToFile").await.unwrap().unwrap().id();
        fs::remove_file(n.root.join("ToFolder")).unwrap();
        fs::remove_dir_all(n.root.join("ToFile")).unwrap();
        n.write("ToFolder/sub/new", b"child");
        n.write("ToFile", b"replacement");
        n.write("Neighbor", b"other");
        let first = n.scan().await;
        assert!(paths(&first).is_empty(), "{first:?}");
        assert_eq!(n.drive("/ToFolder").await.unwrap(), b"original");
        assert_eq!(n.drive("/ToFile/old/item").await.unwrap(), b"nested");
        assert_eq!(n.drive("/Neighbor").await.unwrap(), b"other");
        n.published().await;
        assert_eq!(n.drive("/ToFolder/sub/new").await.unwrap(), b"child");
        assert_eq!(n.drive("/ToFile").await.unwrap(), b"replacement");
        let trash = n
            .space
            .directory()
            .await
            .unwrap()
            .trash_roots()
            .await
            .unwrap();
        assert_eq!(trash.len(), 2);
        for id in [file, folder] {
            assert!(trash.iter().any(|row| row.id == id));
        }
        n.published().await;
    });
}

#[test]
fn external_type_replacements_keep_independent_drive_changes() {
    run_local(async {
        let n = Native::start().await;
        n.write("File", b"original");
        for folder in ["Folder", "WithDoc"] {
            n.write(&format!("{folder}/old/item"), b"nested");
        }
        n.published().await;
        fs::remove_file(n.root.join("File")).unwrap();
        n.write("File/sub/new", b"child");
        for folder in ["Folder", "WithDoc"] {
            fs::remove_dir_all(n.root.join(folder)).unwrap();
            n.write(folder, b"replacement");
        }
        n.scan().await;
        put(&n.space, "/File", b"updated file").await;
        put(&n.space, "/Folder/old/item", b"updated child").await;
        n.space.doc("/WithDoc/old/Notes").await.unwrap();
        for _ in 0..3 {
            let status = n.scan().await;
            assert_eq!(paths(&status), ["File", "Folder", "WithDoc"]);
            assert_eq!(n.drive("/File").await.unwrap(), b"updated file");
            assert_eq!(n.drive("/Folder/old/item").await.unwrap(), b"updated child");
            assert_eq!(n.drive("/WithDoc/old/item").await.unwrap(), b"nested");
            assert!(n.space.node("/WithDoc/old/Notes").await.unwrap().is_some());
            assert_eq!(n.external("File/sub/new").unwrap(), b"child");
            for folder in ["Folder", "WithDoc"] {
                assert_eq!(n.external(folder).unwrap(), b"replacement");
            }
        }
    });
}

#[test]
fn hidden_mount_files_explain_a_blocked_drive_replacement() {
    run_local(async {
        let n = Native::start_on(test_mount()).await;
        n.write("X/a", b"first");
        n.write("X/.DS_Store", b"other app");
        n.write("X/@eaDir/info", b"index");
        n.published().await;
        let folder = n.space.node("/X").await.unwrap().unwrap();
        folder.delete().await.unwrap();
        put(&n.space, "/X", b"now a file").await;
        put(&n.space, "/Y", b"neighbour").await;
        let reads = || {
            n.env
                .server
                .server()
                .state()
                .pools
                .export_reads
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = reads();
        for _ in 0..3 {
            let status = n.scan().await;
            assert_eq!(paths(&status), ["X"]);
            assert!(
                status.issues[0].reason.contains("hidden files"),
                "{status:?}"
            );
            assert_eq!(n.external("X/.DS_Store").unwrap(), b"other app");
            assert_eq!(n.external("X/@eaDir/info").unwrap(), b"index");
            assert!(n.external("X/a").is_none());
            assert_eq!(n.external("Y").unwrap(), b"neighbour");
        }
        assert_eq!(reads() - before, 1, "only Y needed to be downloaded");
        fs::remove_file(n.root.join("X/.DS_Store")).unwrap();
        fs::remove_dir_all(n.root.join("X/@eaDir")).unwrap();
        n.published().await;
        assert_eq!(n.external("X").unwrap(), b"now a file");
    });
}

#[test]
fn drive_type_replacements_keep_independent_mount_changes() {
    run_local(async {
        let n = Native::start().await;
        let file = put(&n.space, "/File", b"original").await;
        put(&n.space, "/Folder/old/item", b"original").await;
        put(&n.space, "/Folder/unmodified", b"untouched").await;
        let folder = n.space.node("/Folder").await.unwrap().unwrap();
        n.published().await;
        file.delete().await.unwrap();
        folder.delete().await.unwrap();
        put(&n.space, "/File/new", b"from Drive").await;
        put(&n.space, "/Folder", b"from Drive").await;
        n.write("File", b"updated file");
        n.write("Folder/old/item", b"updated child");
        n.write("Folder/new", b"another file");
        for _ in 0..3 {
            let status = n.scan().await;
            assert!(!paths(&status).is_empty());
            assert_eq!(n.drive("/File/new").await.unwrap(), b"from Drive");
            assert_eq!(n.drive("/Folder").await.unwrap(), b"from Drive");
            assert_eq!(n.external("File").unwrap(), b"updated file");
            assert_eq!(n.external("Folder/old/item").unwrap(), b"updated child");
            assert_eq!(n.external("Folder/new").unwrap(), b"another file");
            assert_eq!(n.external("Folder/unmodified").unwrap(), b"untouched");
        }
    });
}

#[test]
fn independent_creations_keep_distinct_external_names_and_extensions() {
    run_local(async {
        let n = Native::start().await;
        let long = "雪".repeat(80);
        for name in [
            "April.pdf",
            "May.pdf",
            &format!("{long}1.txt"),
            &format!("{long}2.txt"),
        ] {
            put(&n.space, &format!("/{name}"), b"Drive").await;
            // Even identical outside bytes belong to distinct files.
            n.write(name, b"outside");
        }
        for _ in 0..2 {
            n.published().await;
            let entries = n.space.list("/").await.unwrap();
            assert_eq!(entries.len(), 8);
            let mut copies = vec![];
            for entry in entries {
                let name = entry.name;
                let bytes = n.external(&name).unwrap();
                assert_eq!(n.drive(&format!("/{name}")).await.unwrap(), bytes);
                if bytes == b"outside" {
                    assert!(name.len() <= 255);
                    copies.push(name);
                }
            }
            assert_eq!(copies.len(), 4);
            for month in ["April", "May"] {
                assert!(
                    copies
                        .iter()
                        .any(|n| n.starts_with(month) && n.ends_with(".pdf"))
                );
            }
            assert_eq!(
                copies
                    .iter()
                    .filter(|n| n.starts_with('雪') && n.ends_with(".txt"))
                    .count(),
                2
            );
        }
    });
}
