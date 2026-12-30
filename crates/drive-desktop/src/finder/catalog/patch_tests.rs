//! Compare incremental changes with a complete projection of the same snapshots.
use super::*;
use crate::mirror::tests::Setup;
use fsync_client::PutSource;
use fsync_e2e::run_local;

fn source(n: u8) -> PutSource {
    PutSource::Bytes(vec![n; 16])
}

impl Catalog {
    async fn check_projection(&mut self, s: &Setup, patchable: bool) {
        let space = &s.mirror.space;
        let snapshot = space.directory().await.unwrap();
        let old = self.listing.as_ref().unwrap();
        assert_eq!(
            self.can_patch_files && self.file_patch(old, &snapshot).await.unwrap().is_some(),
            patchable
        );
        self.refresh(&s.mac.sync, space).await.unwrap();
        // A fresh walk must produce byte-identical records. Even one stale
        // folder version would advance the anchor.
        let anchor = self.current().unwrap();
        self.listing = None;
        self.refresh(&s.mac.sync, space).await.unwrap();
        assert_eq!(self.current().unwrap(), anchor);
    }
}

#[test]
fn file_updates_publish_all_ancestors_and_pins_atomically() {
    run_local(async {
        let s = Setup::new().await;
        let sync = &s.mac.sync;
        let space = &s.mirror.space;
        let group = space.mkdir("/Projects").await.unwrap();
        let folder = group.create_folder("Research").await.unwrap();
        let a = folder
            .create_file("A", source(1), Default::default())
            .await
            .unwrap();
        folder
            .create_file("B", source(2), Default::default())
            .await
            .unwrap();
        group.create_folder("Other").await.unwrap();
        s.mac.flush().await;
        let mut cat = Catalog::open(&s.data()).unwrap();
        cat.refresh(sync, space).await.unwrap();
        cat.pin(&[group.id()], true).unwrap();
        cat.refresh(sync, space).await.unwrap();
        let old = cat.listing.clone().unwrap();
        let head = cat.current().unwrap();
        let original = cat.entry(a.id()).unwrap().unwrap();
        a.write(source(3), Default::default()).await.unwrap();
        let files = folder
            .create_files(vec![
                ("C".into(), source(4), Default::default()),
                ("D".into(), source(5), Default::default()),
            ])
            .await
            .unwrap();
        // Fail the second row, after both tables already changed.
        cat.db
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_insert BEFORE INSERT ON changes
             WHEN (SELECT max(seq) FROM changes) > {}
             BEGIN SELECT RAISE(ABORT,'busy'); END;",
                cat.head().unwrap()
            ))
            .unwrap();
        assert!(cat.refresh(sync, space).await.is_err());
        assert_eq!(cat.current().unwrap(), head);
        assert_eq!(cat.entry(a.id()).unwrap().unwrap(), original);
        assert!(
            cat.listing
                .as_ref()
                .unwrap()
                .same_state(&old)
                .await
                .unwrap()
        );
        cat.db.execute_batch("DROP TRIGGER fail_insert").unwrap();
        cat.check_projection(&s, true).await;
        let result = cat.changes(None, head["anchor"].as_str().unwrap()).unwrap();
        assert_eq!(result["items"].as_array().unwrap().len(), 5);
        assert!(result["removed"].as_array().unwrap().is_empty());
        for id in [
            a.id(),
            files[0].id(),
            files[1].id(),
            group.id(),
            folder.id(),
        ] {
            assert!(cat.entry(id).unwrap().unwrap().pinned);
        }
    });
}

#[test]
fn file_changes_recheck_names_and_fall_back_on_structural_edits() {
    run_local(async {
        let s = Setup::new().await;
        let space = &s.mirror.space;
        let mut cat = Catalog::open(&s.data()).unwrap();
        let folder = space.mkdir("/Research").await.unwrap();
        let a = folder
            .create_file("A", source(1), Default::default())
            .await
            .unwrap();
        let sibling = folder
            .create_file("B", source(9), Default::default())
            .await
            .unwrap();
        cat.refresh(&s.mac.sync, space).await.unwrap();
        let root = space
            .put("/report", source(2), Default::default())
            .await
            .unwrap();
        cat.check_projection(&s, true).await;
        assert!(!cat.entry(root.id()).unwrap().unwrap().pinned);
        root.write(source(3), Default::default()).await.unwrap();
        cat.check_projection(&s, true).await;
        root.write(source(4), Default::default()).await.unwrap();
        a.write(source(5), Default::default()).await.unwrap();
        cat.check_projection(&s, false).await;
        a.rename("renamed").await.unwrap();
        cat.check_projection(&s, false).await;
        folder
            .create_file("RENAMED", source(6), Default::default())
            .await
            .unwrap();
        cat.check_projection(&s, false).await;
        // Both colliding names are read-only. An update elsewhere does
        // not change their aliases. An update to either one must rescan.
        assert!(cat.entry(a.id()).unwrap().unwrap().read_only);
        root.write(source(7), Default::default()).await.unwrap();
        cat.check_projection(&s, true).await;
        // Rehash the folder with both aliases among the unchanged siblings.
        sibling.write(source(10), Default::default()).await.unwrap();
        cat.check_projection(&s, true).await;
        a.write(source(8), Default::default()).await.unwrap();
        cat.check_projection(&s, false).await;
        a.delete().await.unwrap();
        cat.check_projection(&s, false).await;
        assert!(cat.can_patch_files);
        root.delete().await.unwrap();
        cat.check_projection(&s, false).await;
        assert!(cat.entry(root.id()).unwrap().is_none());
    });
}

#[test]
fn an_edit_on_another_device_keeps_the_document_sibling_and_folder_version() {
    run_local(async {
        let s = Setup::new().await;
        let folder = s.other.mkdir("/Reports").await.unwrap();
        let doc = folder.create_document("Notes").await.unwrap();
        let file = folder
            .create_file("Budget", source(1), Default::default())
            .await
            .unwrap();
        s.web.flush().await;
        s.mac.flush().await;
        let mut cat = Catalog::open(&s.data()).unwrap();
        cat.refresh(&s.mac.sync, &s.mirror.space).await.unwrap();
        let id = doc.node().id();
        assert_eq!(cat.entry(id).unwrap().unwrap().name, "Notes.txt");
        file.write(source(2), Default::default()).await.unwrap();
        s.web.flush().await;
        s.mac.flush().await;
        cat.check_projection(&s, true).await;
        folder
            .create_file("Notes.txt", source(3), Default::default())
            .await
            .unwrap();
        s.web.flush().await;
        s.mac.flush().await;
        cat.check_projection(&s, false).await;
        assert_ne!(cat.entry(id).unwrap().unwrap().name, "Notes.txt");
    });
}

#[test]
fn concurrent_writes_mark_the_file_read_only_and_update_its_folder() {
    run_local(async {
        let s = Setup::new().await;
        let space = &s.mirror.space;
        let folder = space.mkdir("/Photos").await.unwrap();
        let a = folder
            .create_file("photo", source(1), Default::default())
            .await
            .unwrap();
        s.mac.flush().await;
        s.web.flush().await;
        let other = s.other.node("/Photos/photo").await.unwrap().unwrap();
        let mut cat = Catalog::open(&s.data()).unwrap();
        cat.refresh(&s.mac.sync, space).await.unwrap();
        let before = cat.entry(folder.id()).unwrap().unwrap();
        a.write(source(2), Default::default()).await.unwrap();
        other.write(source(3), Default::default()).await.unwrap();
        s.mac.flush().await;
        s.web.flush().await;
        s.mac.flush().await;
        assert_eq!(a.conflicts().await.unwrap().len(), 2);
        cat.check_projection(&s, true).await;
        assert!(cat.entry(a.id()).unwrap().unwrap().read_only);
        assert_ne!(
            cat.entry(folder.id()).unwrap().unwrap().metadata,
            before.metadata
        );
    });
}

#[test]
fn wide_batches_and_checkpoint_changes_rebuild_the_catalog() {
    run_local(async {
        let s = Setup::new().await;
        let space = &s.mirror.space;
        let folder = space.mkdir("/Batch").await.unwrap();
        let mut cat = Catalog::open(&s.data()).unwrap();
        cat.refresh(&s.mac.sync, space).await.unwrap();
        let head = cat.current().unwrap();
        for start in (0..=BATCH).step_by(32) {
            let files = (start..(start + 32).min(BATCH + 1))
                .map(|i| (i.to_string(), source(1), Default::default()))
                .collect();
            folder.create_files(files).await.unwrap();
        }
        cat.check_projection(&s, false).await;
        let first = cat
            .changes(Some(folder.id()), head["anchor"].as_str().unwrap())
            .unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), BATCH);
        assert_eq!(first["more"], true);
        let last = cat
            .changes(Some(folder.id()), first["anchor"].as_str().unwrap())
            .unwrap();
        assert_eq!(last["items"].as_array().unwrap().len(), 1);
        assert_eq!(last["more"], false);
        s.mac.flush().await;
        space.checkpoint_now().await.unwrap();
        let file = folder
            .create_file("next", source(2), Default::default())
            .await
            .unwrap();
        cat.check_projection(&s, false).await;
        file.write(source(3), Default::default()).await.unwrap();
        cat.check_projection(&s, true).await;
    });
}

#[test]
fn file_additions_observe_the_full_path_limit() {
    run_local(async {
        let s = Setup::new().await;
        let space = &s.mirror.space;
        let mut folder = space.mkdir("/Lab").await.unwrap();
        let mut len = "Lab/".len();
        let part = "a".repeat(240);
        for _ in 0..12 {
            folder = folder.create_folder(&part).await.unwrap();
            len += part.len() + 1;
        }
        let mut cat = Catalog::open(&s.data()).unwrap();
        cat.refresh(&s.mac.sync, space).await.unwrap();
        let limit = disk::MAX_PATH_BYTES - len;
        let safe = folder
            .create_file(&"a".repeat(limit), source(1), Default::default())
            .await
            .unwrap();
        cat.check_projection(&s, true).await;
        assert!(!cat.entry(safe.id()).unwrap().unwrap().read_only);
        let long = folder
            .create_file(&"b".repeat(limit + 1), source(2), Default::default())
            .await
            .unwrap();
        cat.check_projection(&s, false).await;
        assert!(cat.entry(long.id()).unwrap().unwrap().read_only);
    });
}

// Runs the same edits against two independent SQLite catalogs. The control
// still checks same_state, but always rebuilds when the tree changed.
#[test]
#[ignore = "manual release benchmark with a 10,200-entry library"]
fn benchmark_finder_refresh() {
    use crate::client::{HOME, NAMESPACE};
    use fsync_e2e::{DeviceOpts, TestEnv};
    use std::time::Instant;

    async fn measure(cat: &mut Catalog, sync: &Sync, space: &Space) -> (u128, Value) {
        let old = cat.current().unwrap();
        let start = Instant::now();
        cat.refresh(sync, space).await.unwrap();
        let changes = cat.changes(None, old["anchor"].as_str().unwrap()).unwrap();
        let micros = start.elapsed().as_micros();
        assert_eq!(changes["items"].as_array().unwrap().len(), 2);
        assert!(changes["removed"].as_array().unwrap().is_empty());
        assert_eq!(changes["more"], false);
        (micros, changes)
    }

    run_local(async {
        let env = TestEnv::default_env().await;
        let user = env.person("catalog@example.org");
        let device = env
            .account(
                &user,
                "Mac",
                DeviceOpts {
                    namespace: NAMESPACE.into(),
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let sync = &device.sync;
        let space = sync.space(HOME).await.unwrap();
        let mut groups = 0;
        let mut edit = None;
        let full = tempfile::tempdir().unwrap();
        let fast = tempfile::tempdir().unwrap();
        let mut control = Catalog::open(full.path()).unwrap();
        let mut incremental = Catalog::open(fast.path()).unwrap();
        println!("entries,sample,full_us,incremental_us");
        for target in [2, 20, 200] {
            while groups < target {
                let folder = space.mkdir(&format!("/Photos-{groups:04}")).await.unwrap();
                let files = (0..50)
                    .map(|i| {
                        (
                            format!("Photo-{i:03}.jpg"),
                            PutSource::Bytes(format!("photo-{groups}-{i}").into_bytes()),
                            Default::default(),
                        )
                    })
                    .collect();
                let files = folder.create_files(files).await.unwrap();
                edit.get_or_insert_with(|| files[0].clone());
                groups += 1;
                if groups % 10 == 0 {
                    sync.flush().await.unwrap();
                }
            }
            sync.flush().await.unwrap();
            space.checkpoint_now().await.unwrap();
            control.refresh(sync, &space).await.unwrap();
            incremental.refresh(sync, &space).await.unwrap();
            assert!(incremental.can_patch_files);
            for sample in 0..6 {
                let bytes = format!("edit{target}-{sample}").into_bytes();
                edit.as_ref()
                    .unwrap()
                    .write(PutSource::Bytes(bytes), Default::default())
                    .await
                    .unwrap();
                control.can_patch_files = false;
                // Alternate who gets the warm state hash and page cache.
                let (baseline, actual) = if sample % 2 == 0 {
                    (
                        measure(&mut control, sync, &space).await,
                        measure(&mut incremental, sync, &space).await,
                    )
                } else {
                    let new = measure(&mut incremental, sync, &space).await;
                    (measure(&mut control, sync, &space).await, new)
                };
                assert_eq!(baseline.1["items"], actual.1["items"]);
                println!("{},{sample},{},{}", target * 51, baseline.0, actual.0);
            }
        }
    });
}
