//! Shares, competing versions and large deletions need a person. Report them,
//! keep the local copy, and never ask twice for the same decision.
use super::*;
use fsync_client::LinkRights;

const NOTE: &str = "This item was shared";

#[test]
fn sharing_a_mirrored_item_keeps_and_reports_the_local_copy() {
    run_local(async {
        for (folder, edited) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut s = Setup::new().await;
            let file = if folder {
                "Projects/plan.md"
            } else {
                "Projects"
            };
            s.put(&format!("/{file}"), b"plan").await;
            s.put("/other", b"other").await;
            s.settle().await;
            if edited {
                s.write(file, "pending edit");
            }
            let item = s.other.node("/Projects").await.unwrap().unwrap();
            item.share_link(LinkRights::Read).await.unwrap();
            s.web.flush().await;
            for restart in [false, true] {
                if restart {
                    s.reopen();
                }
                let out = s.rest().await;
                assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
                assert_eq!(out.issues[0].path, "Projects");
                assert!(out.issues[0].reason.starts_with(NOTE));
                assert!(out.review.is_none());
            }
            // Later edits stay here too, and are still reported.
            s.write(file, "later edit");
            if folder {
                s.write("Projects/new", "new");
            }
            s.write("other", "other edit");
            assert_eq!(s.rest().await.issues.len(), 1);
            assert_eq!(fs::read(s.path.join(file)).unwrap(), b"later edit");
            assert_eq!(s.read("/other").await, b"other edit");

            // Renaming the copy turns it into a separate private item.
            fs::rename(s.path.join("Projects"), s.path.join("Projects (mine)")).unwrap();
            let out = s.rest().await;
            assert!(out.issues.is_empty(), "{:?}", out.issues);
            let copy = file.replacen("Projects", "/Projects (mine)", 1);
            assert_eq!(s.read(&copy).await, b"later edit");
            assert!(s.other.node("/Projects").await.unwrap().is_some());
        }
    })
}

#[test]
fn a_shared_copy_can_be_removed_and_never_blocks_the_name() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/Projects/plan.md", b"plan").await;
        s.put("/note", b"note").await;
        s.settle().await;
        let item = s.other.node("/Projects").await.unwrap().unwrap();
        item.share_link(LinkRights::Read).await.unwrap();
        // Renaming the shared folder doesn't take the copy away silently.
        let dir = s.other.directory().await.unwrap();
        let dir = dir.children(ROOT, None, 9).await.unwrap();
        let mount = dir.iter().find(|n| n.mount.is_some()).unwrap().id;
        let shared = s.other.node_by_id(mount).await.unwrap().unwrap();
        shared.rename("Team projects").await.unwrap();
        let out = s.rest().await;
        assert!(out.issues[0].reason.starts_with(NOTE));
        assert!(s.path.join("Projects/plan.md").exists());
        // Another item can want the name. Both problems stay visible.
        let note = s.other.node("/note").await.unwrap().unwrap();
        note.rename("Projects").await.unwrap();
        let out = s.rest().await;
        assert!(out.issues.iter().any(|i| i.path == "Projects"));
        assert!(out.issues.iter().any(|i| i.path == "note"));
        fs::remove_dir_all(s.path.join("Projects")).unwrap();
        let out = s.rest().await;
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert_eq!(fs::read(s.path.join("Projects")).unwrap(), b"note");
        assert!(s.other.node("/Team projects").await.unwrap().is_some());
    })
}

#[test]
fn sharing_a_linked_location_explains_why_it_stopped() {
    run_local(async {
        let s = Setup::new().await;
        let folder = s._tmp.path().join("Studio");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("logo"), b"logo").unwrap();
        let id = s.attach(&folder, "Studio").await;
        s.locations().await;
        let item = s.other.node("/Studio").await.unwrap().unwrap();
        item.share_link(LinkRights::Read).await.unwrap();
        fs::write(folder.join("logo"), b"edited").unwrap();
        let out = s.locations().await;
        assert!(out.locations[&id].contains("was shared"));
        assert_eq!(fs::read(folder.join("logo")).unwrap(), b"edited");
    })
}

impl Setup {
    fn delete(&self, range: std::ops::Range<usize>) {
        for i in range {
            fs::remove_file(self.path.join(format!("{i:03}"))).unwrap();
        }
    }
    async fn photos(&self, n: usize) {
        for i in 0..n {
            self.write(&format!("{i:03}"), &format!("photo {i}"));
        }
        self.write("keep", "keep");
        self.rest().await;
        self.rest().await;
    }
    async fn live(&self) -> usize {
        let dir = self.other.directory().await.unwrap();
        dir.children(ROOT, None, 512).await.unwrap().len()
    }
    /// One pass that deletes a batch.
    async fn batch(&self) -> Outcome {
        self.mac.flush().await;
        let out = self.mirror.run().await.unwrap();
        self.mac.flush().await;
        self.web.flush().await;
        out
    }
}

#[test]
fn one_approval_covers_every_batch_of_a_large_deletion() {
    run_local(async {
        for count in [65, 200] {
            let s = Setup::new().await;
            s.photos(count).await;
            assert_eq!(s.live().await, count + 1);
            s.delete(0..count);
            let review = s.rest().await.review.expect("review");
            assert_eq!(review.count, count);
            let choice = Some((review.token, true));
            s.mirror.control.choice.replace(choice);
            let mut left = count;
            while left > 0 {
                let out = s.batch().await;
                assert!(out.more && out.review.is_none());
                left = left.saturating_sub(64);
                assert_eq!(s.live().await, left + 1);
            }
            let out = s.rest().await;
            assert!(out.review.is_none() && out.issues.is_empty());
            assert!(s.mirror.control.approved.borrow().is_empty());
        }
    })
}

#[test]
fn an_approval_never_extends_to_later_changes() {
    run_local(async {
        let mut s = Setup::new().await;
        s.photos(140).await;
        s.delete(0..130);
        let review = s.rest().await.review.unwrap();
        let choice = Some((review.token, true));
        s.mirror.control.choice.replace(choice);
        s.batch().await;
        // Edited in Drive before its batch. The newer version comes back.
        s.put("/100", b"edited in Drive").await;
        // Put back here, noticed, and deleted again.
        s.write("101", "photo 101");
        s.batch().await;
        s.batch().await;
        fs::remove_file(s.path.join("101")).unwrap();
        // Not part of the reviewed list.
        s.delete(130..136);
        let review = s.rest().await.review.expect("a new decision");
        assert_eq!(fs::read(s.path.join("100")).unwrap(), b"edited in Drive");
        assert!(
            review
                .paths
                .iter()
                .all(|p| p.as_str() >= "130" || p == "101")
        );
        assert!((6..=7).contains(&review.count), "{review:?}");
        assert!(s.other.node("/130").await.unwrap().is_some());
        assert!(s.other.node("/129").await.unwrap().is_none());

        // A decision isn't kept across a restart. Asking again is safe.
        let choice = Some((review.token, true));
        s.mirror.control.choice.replace(choice);
        s.reopen();
        assert!(s.rest().await.review.is_some());
        assert!(s.other.node("/130").await.unwrap().is_some());
    })
}

#[test]
fn an_offline_approval_is_applied_once_drive_is_reachable() {
    run_local(async {
        let s = Setup::new().await;
        s.photos(70).await;
        s.delete(0..70);
        let review = s.rest().await.review.unwrap();
        s.mac.net.set_offline(true);
        let choice = Some((review.token, true));
        s.mirror.control.choice.replace(choice);
        let _ = s.mac.sync.flush().await;
        for _ in 0..3 {
            match s.mirror.run().await {
                Ok(out) => assert!(out.review.is_none()),
                Err(e) => assert!(matches!(e, Error::Sync(fsync_client::Error::Offline))),
            }
        }
        assert_eq!(s.live().await, 71);
        s.mac.net.set_offline(false);
        assert!(s.rest().await.review.is_none());
        assert_eq!(s.live().await, 1);
    })
}

fn allow(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn items_without_permission_are_named_and_never_read_as_deleted() {
    run_local(async {
        let s = Setup::new().await;
        for path in [
            "file", "renamed", "vault/a", "moved/a", "listed/a", "healthy",
        ] {
            s.put(&format!("/{path}"), path.as_bytes()).await;
        }
        s.settle().await;
        allow(&s.path.join("file"), 0);
        allow(&s.path.join("renamed"), 0);
        allow(&s.path.join("vault"), 0);
        allow(&s.path.join("listed"), 0o400);
        // Unreadable under a new name.
        fs::rename(s.path.join("renamed"), s.path.join("renamed2")).unwrap();
        fs::rename(s.path.join("moved"), s.path.join("moved2")).unwrap();
        allow(&s.path.join("moved2"), 0);
        if fs::read(s.path.join("file")).is_ok() {
            return; // Permissions don't apply to an administrator.
        }
        s.write("healthy", "edited");
        // Longer than the grace period for a small deletion.
        for _ in 0..2 {
            let out = s.rest().await;
            assert!(out.review.is_none(), "{:?}", out.review);
            let named: BTreeSet<_> = out.issues.iter().map(|i| i.path.as_str()).collect();
            let expected = ["file", "listed", "moved2", "renamed2", "vault"];
            assert!(expected.iter().all(|p| {
                named
                    .iter()
                    .any(|n| n == p || n.starts_with(&format!("{p}/")))
            }));
            assert!(out.issues.iter().all(|i| i.reason.contains("permissions")));
            tokio::time::sleep(Duration::from_millis(3200)).await;
        }
        assert_eq!(s.read("/healthy").await, b"edited");
        for path in ["file", "renamed", "vault/a", "moved/a", "listed/a"] {
            assert_eq!(s.read(&format!("/{path}")).await, path.as_bytes());
        }
        for path in ["file", "renamed2"] {
            allow(&s.path.join(path), 0o600);
        }
        for path in ["vault", "moved2", "listed"] {
            allow(&s.path.join(path), 0o700);
        }
        s.settle().await;
        assert_eq!(s.read("/renamed2").await, b"renamed");
        assert_eq!(s.read("/moved2/a").await, b"moved/a");
        let trash = s.other.directory().await.unwrap();
        assert!(trash.trash_roots().await.unwrap().is_empty());
    })
}

#[test]
fn a_write_protected_folder_does_not_stop_other_items() {
    run_local(async {
        let s = Setup::new().await;
        for path in ["ro/old", "ro/gone", "ro/deep/a", "healthy"] {
            s.put(&format!("/{path}"), path.as_bytes()).await;
        }
        s.settle().await;
        allow(&s.path.join("ro"), 0o500);
        if fs::write(s.path.join("ro/probe"), b"").is_ok() {
            return;
        }
        let gone = s.other.node("/ro/gone").await.unwrap().unwrap();
        gone.delete().await.unwrap();
        let old = s.other.node("/ro/old").await.unwrap().unwrap();
        old.rename("new").await.unwrap();
        s.put("/ro/more/b", b"b").await;
        s.put("/healthy", b"from the web").await;
        let out = s.rest().await;
        for path in ["ro/gone", "ro/old", "ro/more"] {
            assert!(
                out.issues.iter().any(|i| i.path == path),
                "{:?}",
                out.issues
            );
        }
        assert_eq!(fs::read(s.path.join("healthy")).unwrap(), b"from the web");
        allow(&s.path.join("ro"), 0o700);
        s.settle().await;
        assert_eq!(fs::read(s.path.join("ro/new")).unwrap(), b"ro/old");
        assert_eq!(fs::read(s.path.join("ro/more/b")).unwrap(), b"b");
        assert!(!s.path.join("ro/gone").exists());
    })
}

#[test]
fn a_broken_main_folder_does_not_stop_linked_locations() {
    run_local(async {
        let s = Setup::new().await;
        let folder = s._tmp.path().join("Studio");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("logo"), b"logo").unwrap();
        s.attach(&folder, "Studio").await;
        s.put("/note", b"note").await;
        assert!(s.locations().await.issues.is_empty());
        // More levels than a scan accepts.
        let mut deep = s.path.join("deep");
        for _ in 0..130 {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(folder.join("logo"), b"edited").unwrap();
        let out = s.locations().await;
        assert_eq!(out.issues.len(), 1);
        assert_eq!(out.issues[0].path, "Drive");
        assert_eq!(s.read("/Studio/logo").await, b"edited");
        assert!(out.items.iter().any(|i| i.path == "note" && i.local));
        fs::remove_dir_all(s.path.join("deep")).unwrap();
        assert!(s.locations().await.issues.is_empty());
    })
}
