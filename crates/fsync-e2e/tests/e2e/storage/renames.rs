//! Renames on volumes which don't report creation times. Ordinary
//! directories emulate them.
use super::isolation::Native;
use super::*;
use fsync_client::NodeId;
use fsync_server::testing::{Emulated, emulate};
use std::fs;

struct Volume {
    // Close everything before the emulation ends.
    native: Native,
    _emulated: Emulated,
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
            _emulated: volume,
        }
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
