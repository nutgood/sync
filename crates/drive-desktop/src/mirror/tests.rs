use super::*;
use crate::{
    auth::Site,
    client::{HOME, NAMESPACE},
    index::Selection,
};
use fsync_client::{KeyChoice, PutSource};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, run_local};
use std::{fs, path::PathBuf};
use tempfile::TempDir;

mod decisions;
mod names;

pub(crate) struct Setup {
    _tmp: TempDir,
    pub path: PathBuf,
    pub mac: TestDevice,
    pub env: TestEnv,
    pub web: TestDevice,
    pub other: Space,
    pub mirror: Mirror,
}
impl Setup {
    pub async fn new() -> Self {
        let env = TestEnv::default_env().await;
        let opts = DeviceOpts {
            namespace: NAMESPACE.into(),
            run: false,
            compact_pages: true,
            ..Default::default()
        };
        let alice = env.person("desk@example.org");
        let web = env.account(&alice, "Web", opts.clone()).await;
        let other = web.sync.space(HOME).await.unwrap();
        web.flush().await;
        let mac = env
            .second_device(&web, "Mac", opts, KeyChoice::Primary)
            .await;
        mac.flush().await;
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("Data");
        fs::create_dir(&data).unwrap();
        let path = tmp.path().join("Drive");
        let root = Root::create(&path, &data).unwrap();
        let db = Rc::new(Index::open(&data).unwrap());
        let space = mac.sync.space(HOME).await.unwrap();
        assert_eq!(space.id(), other.id());
        db.configure(&Profile {
            site: Site {
                drive: String::new(),
                api: String::new(),
                provider: None,
                issuer: None,
                salt: String::new(),
                local: true,
            },
            identity: "alice".into(),
            name: "Alice".into(),
            label: "Mac".into(),
            unverified: false,
            space: Some(space.id()),
            binding: Some(root.binding.clone()),
            locations: Vec::new(),
            selection: Selection::default(),
            paused: false,
            has_primary: true,
            readable_home: false,
            ask_before_delete: false,
        })
        .unwrap();
        let mirror = Mirror {
            root,
            db,
            sync: mac.sync.clone(),
            space,
            control: Rc::default(),
        };
        Self {
            _tmp: tmp,
            path,
            mac,
            env,
            web,
            other,
            mirror,
        }
    }
    pub async fn settle(&self) -> Outcome {
        for _ in 0..15 {
            self.web.flush().await;
            self.mac.flush().await;
            let out = self.mirror.run().await.expect("scan");
            assert!(out.issues.is_empty(), "issues: {:?}", out.issues);
            if !out.more {
                self.web.flush().await;
                return out;
            }
        }
        panic!("no convergence")
    }
    pub async fn put(&self, path: &str, bytes: &[u8]) {
        self.other
            .put(path, PutSource::Bytes(bytes.to_owned()), Default::default())
            .await
            .unwrap();
        self.web.flush().await;
    }
    async fn read(&self, path: &str) -> Vec<u8> {
        self.other
            .node(path)
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap()
    }
}

#[test]
fn finder_and_web_round_trip_stable_ids_and_content() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/hello.txt", b"hello").await;
        s.put("/empty", b"").await;
        s.settle().await;
        assert_eq!(fs::read(s.path.join("hello.txt")).unwrap(), b"hello");
        let id = s.other.node("/hello.txt").await.unwrap().unwrap().id();
        fs::create_dir_all(s.path.join("Projects/Drive")).unwrap();
        fs::rename(
            s.path.join("hello.txt"),
            s.path.join("Projects/Drive/report.txt"),
        )
        .unwrap();
        fs::write(s.path.join("Projects/Drive/empty"), b"").unwrap();
        s.settle().await;
        assert_eq!(
            s.other
                .node("/Projects/Drive/report.txt")
                .await
                .unwrap()
                .unwrap()
                .id(),
            id
        );
        assert_eq!(s.read("/Projects/Drive/empty").await, b"");
        fs::write(s.path.join("new.tmp"), b"edited on Mac").unwrap();
        fs::rename(
            s.path.join("new.tmp"),
            s.path.join("Projects/Drive/report.txt"),
        )
        .unwrap();
        s.settle().await;
        assert_eq!(s.read("/Projects/Drive/report.txt").await, b"edited on Mac");
        s.other
            .node("/Projects")
            .await
            .unwrap()
            .unwrap()
            .rename("Client")
            .await
            .unwrap();
        s.put("/Client/Drive/report.txt", b"edited on web").await;
        s.settle().await;
        assert_eq!(
            fs::read(s.path.join("Client/Drive/report.txt")).unwrap(),
            b"edited on web"
        );
        assert!(!s.path.join("Projects").exists());
        fs::rename(s.path.join("Client/Drive"), s.path.join("Drafts")).unwrap();
        s.settle().await;
        assert_eq!(
            s.other
                .node("/Drafts/report.txt")
                .await
                .unwrap()
                .unwrap()
                .id(),
            id
        );
        let count = s.mirror.db.activity().unwrap().len();
        assert_eq!(s.settle().await.verified, 5);
        assert_eq!(s.mirror.db.activity().unwrap().len(), count);
    })
}
#[test]
fn concurrent_edits_keep_both_and_remote_delete_preserves_local_changes() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/notes.txt", b"before").await;
        s.settle().await;
        fs::write(s.path.join("notes.txt"), b"local").unwrap();
        s.put("/notes.txt", b"fresh cloud text").await;
        s.mac.flush().await;
        let out = s.mirror.run().await.unwrap();
        assert_eq!(out.issues.len(), 1);
        let copy = &out.issues[0].path;
        assert!(copy.contains("Mac conflict"), "{copy}");
        assert_eq!(fs::read(s.path.join(copy)).unwrap(), b"local");
        assert_eq!(
            fs::read(s.path.join("notes.txt")).unwrap(),
            b"fresh cloud text"
        );
        s.settle().await;
        assert_eq!(s.read(&format!("/{copy}")).await, b"local");
        fs::write(s.path.join("notes.txt"), b"local again").unwrap();
        s.other
            .node("/notes.txt")
            .await
            .unwrap()
            .unwrap()
            .delete()
            .await
            .unwrap();
        s.web.flush().await;
        s.mac.flush().await;
        let out = s.mirror.run().await.unwrap();
        assert_eq!(out.issues.len(), 1);
        assert_eq!(
            fs::read(s.path.join(&out.issues[0].path)).unwrap(),
            b"local again"
        );
        s.settle().await;
    })
}

#[test]
fn folder_delete_needs_current_approval_and_remote_changes_win_over_absence() {
    run_local(async {
        let s = Setup::new().await;
        fs::create_dir(s.path.join("Client")).unwrap();
        fs::write(s.path.join("Client/a"), b"A").unwrap();
        s.settle().await;
        fs::remove_dir_all(s.path.join("Client")).unwrap();
        let review = s.settle().await.review.unwrap();
        assert_eq!(review.count, 2);
        s.put("/Client/new", b"new file").await;
        s.mirror.control.choice.replace(Some((review.token, true)));
        s.settle().await;
        assert_eq!(s.read("/Client/a").await, b"A");
        assert_eq!(fs::read(s.path.join("Client/new")).unwrap(), b"new file");
        fs::remove_dir_all(s.path.join("Client")).unwrap();
        let review = s.settle().await.review.unwrap();
        assert_eq!(review.count, 3);
        s.mirror.control.choice.replace(Some((review.token, false)));
        s.settle().await;
        assert_eq!(fs::read(s.path.join("Client/a")).unwrap(), b"A");
        let folder = s.other.node("/Client").await.unwrap().unwrap();
        fs::remove_dir_all(s.path.join("Client")).unwrap();
        let review = s.settle().await.review.unwrap();
        s.mirror.control.choice.replace(Some((review.token, true)));
        s.settle().await;
        assert!(s.other.node("/Client").await.unwrap().is_none());
        folder.undelete().await.unwrap();
        s.settle().await;
        assert_eq!(fs::read(s.path.join("Client/a")).unwrap(), b"A");
    })
}

#[test]
fn selected_folders_and_remote_removal_keep_a_recoverable_copy() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/local", b"A").await;
        s.put("/online", b"B").await;
        let a = s.other.node("/local").await.unwrap().unwrap();
        let b = s.other.node("/online").await.unwrap().unwrap();
        let mut profile = s.mirror.db.profile().unwrap().unwrap();
        profile.selection = Selection {
            all: false,
            exceptions: BTreeSet::from([a.id()]),
        };
        s.mirror.db.configure(&profile).unwrap();
        s.settle().await;
        assert_eq!(fs::read(s.path.join("local")).unwrap(), b"A");
        assert!(!s.path.join("online").exists());
        fs::write(s.path.join("created here"), b"new").unwrap();
        s.settle().await;
        assert_eq!(s.read("/created here").await, b"new");
        assert!(s.path.join("created here").is_file());
        profile = s.mirror.db.profile().unwrap().unwrap();
        profile.selection.exceptions.remove(&a.id());
        profile.selection.include(b.id());
        s.mirror.db.configure(&profile).unwrap();
        s.settle().await;
        assert!(!s.path.join("local").exists());
        assert_eq!(s.read("/local").await, b"A");
        b.delete().await.unwrap();
        s.settle().await;
        assert!(!s.path.join("online").exists());
        let copies: BTreeSet<_> = fs::read_dir(s.path.join(".drive-local/Recovered"))
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect();
        assert_eq!(copies, BTreeSet::from([b"A".to_vec(), b"B".to_vec()]));
    })
}

#[test]
fn restart_keeps_staged_offline_bytes_and_the_empty_file() {
    run_local(async {
        let mut s = Setup::new().await;
        s.settle().await;
        s.mac.net.set_offline(true);
        let payload: Vec<_> = (0..5_900_003_u64)
            .map(|i| ((i * 100000007) >> 5) as u8)
            .collect();
        fs::write(s.path.join("pending.bin"), &payload).unwrap();
        fs::write(s.path.join("zero"), []).unwrap();
        let result = s.mirror.run().await.unwrap();
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert!(s.mac.sync.status().pending_batches >= 1);
        drop(s.mirror);
        s.mac = s.mac.restart(&s.env).await;
        s.mac.net.set_offline(false);
        let db = Rc::new(Index::open(&s._tmp.path().join("Data")).unwrap());
        let root = Root::open(db.profile().unwrap().unwrap().binding.unwrap()).unwrap();
        s.mirror = Mirror {
            root,
            db,
            sync: s.mac.sync.clone(),
            space: s.mac.sync.space(HOME).await.unwrap(),
            control: Rc::default(),
        };
        s.settle().await;
        assert_eq!(s.read("/pending.bin").await, payload);
        assert_eq!(s.read("/zero").await, b"");
    })
}

#[test]
fn committed_offline_edit_survives_a_later_competing_head_in_finder() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/notes.txt", b"base").await;
        s.settle().await;
        let web = s.other.node("/notes.txt").await.unwrap().unwrap();
        s.mac.net.set_offline(true);
        s.web.net.set_offline(true);
        fs::write(s.path.join("notes.txt"), b"Mac offline").unwrap();
        let out = s.mirror.run().await.unwrap();
        assert!(out.issues.is_empty());
        assert!(s.mac.sync.status().pending_batches > 0);
        web.write(
            PutSource::Bytes(b"Web offline".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
        // This Mac's version is already saved as the local baseline. A
        // different device wins the ordering when it commits second.
        s.mac.net.set_offline(false);
        s.mac.flush().await;
        s.web.net.set_offline(false);
        s.web.flush().await;
        s.mac.flush().await;
        assert_eq!(web.conflicts().await.unwrap().len(), 2);
        let result = s.mirror.run().await.unwrap();
        assert_eq!(fs::read(s.path.join("notes.txt")).unwrap(), b"Web offline");
        let copy = result
            .issues
            .iter()
            .find(|i| i.path.contains("Mac conflict"))
            .expect("Finder should retain the offline Mac edit too");
        assert_eq!(fs::read(s.path.join(&copy.path)).unwrap(), b"Mac offline");
        // A rescan must not duplicate the conflict copy or resolve any heads.
        // It also has to end, or nothing else could be done with this file.
        let mut passes = 0;
        while s.mirror.run().await.unwrap().more {
            s.mac.flush().await;
            passes += 1;
            assert!(passes < 4, "an open conflict must not cause endless scans");
        }
        let result = s.mirror.run().await.unwrap();
        assert!(!result.more);
        assert!(result.issues.iter().any(|i| i.path == "notes.txt"));
        s.mac.flush().await;
        s.web.flush().await;
        assert_eq!(web.conflicts().await.unwrap().len(), 2);
        assert_eq!(s.read(&format!("/{}", copy.path)).await, b"Mac offline");
        assert_eq!(fs::read_dir(&s.path).unwrap().count(), 3);
    })
}

#[test]
fn case_only_renames_preserve_file_and_folder_identity() {
    run_local(async {
        let s = Setup::new().await;
        let folder = s.other.mkdir("/Plans").await.unwrap();
        s.put("/Plans/Résumé.txt", "Résumé".as_bytes()).await;
        s.settle().await;
        let file = s.other.node("/Plans/Résumé.txt").await.unwrap().unwrap();
        folder.rename("plans").await.unwrap();
        file.rename("résumé.txt").await.unwrap();
        s.settle().await;
        let path = s.path.join("plans/résumé.txt");
        assert_eq!(fs::read(&path).unwrap(), "Résumé".as_bytes());
        assert!(
            s.mirror
                .root
                .scan()
                .await
                .unwrap()
                .files
                .contains_key("plans/résumé.txt")
        );
        fs::rename(&path, s.path.join("plans/RÉSUMÉ.txt")).unwrap();
        s.settle().await;
        assert_eq!(
            s.other
                .node("/plans/RÉSUMÉ.txt")
                .await
                .unwrap()
                .unwrap()
                .id(),
            file.id()
        );
    })
}

#[test]
fn folder_reviews_index_only_the_exact_subtree() {
    run_local(async {
        let s = Setup::new().await;
        for folder in ["Photos", "Photos.2025", "Photos2", "Photos old"] {
            fs::create_dir(s.path.join(folder)).unwrap();
            fs::write(s.path.join(folder).join("Name"), folder).unwrap();
        }
        fs::create_dir(s.path.join("Photos/June")).unwrap();
        fs::write(s.path.join("Photos/June/4.jpg"), b"June").unwrap();
        s.settle().await;
        fs::remove_dir_all(s.path.join("Photos")).unwrap();
        let review = s.settle().await.review.unwrap();
        assert_eq!(review.paths, ["Photos"]);
        assert_eq!(review.count, 4);
        s.mirror.control.choice.replace(Some((review.token, true)));
        s.settle().await;
        assert!(s.other.node("/Photos").await.unwrap().is_none());
        let bases = s.mirror.db.bases().unwrap();
        assert_eq!(bases.len(), 6);
        for sibling in ["Photos.2025", "Photos2", "Photos old"] {
            assert_eq!(
                s.read(&format!("/{sibling}/Name")).await,
                sibling.as_bytes()
            );
        }
    })
}

impl Setup {
    pub fn data(&self) -> PathBuf {
        self._tmp.path().join("Data")
    }
    fn preview(&self, path: &std::path::Path) -> Result<crate::disk::Candidate> {
        let p = self.mirror.db.profile()?.unwrap();
        let mut bindings = vec![p.binding.unwrap()];
        bindings.extend(p.locations.into_iter().map(|l| l.binding));
        Root::inspect_location(path, &self.data(), &bindings)
    }
    async fn attach(&self, path: &std::path::Path, name: &str) -> NodeId {
        let preview = self.preview(path).unwrap();
        crate::worker::locations::attach(
            &self.mirror.db,
            &self.mirror.space,
            self.data(),
            preview,
            name.into(),
            self.mac.sync.transfer(),
        )
        .await
        .unwrap()
    }
    async fn locations(&self) -> Outcome {
        for _ in 0..12 {
            self.web.flush().await;
            self.mac.flush().await;
            let out = crate::worker::locations::scan(
                self.mirror.db.clone(),
                self.mac.sync.clone(),
                self.mirror.space.clone(),
                self.mirror.control.clone(),
            )
            .await
            .unwrap();
            if !out.more {
                self.mac.flush().await;
                self.web.flush().await;
                return out;
            }
        }
        panic!("external locations did not converge")
    }
}

#[test]
fn external_file_and_folder_are_two_way_and_do_not_duplicate_or_disclose_siblings() {
    run_local(async {
        let mut s = Setup::new().await;
        let docs = s._tmp.path().join("Documents");
        let folder = docs.join("Project");
        let single = docs.join("receipt.pdf");
        fs::create_dir_all(folder.join("Art")).unwrap();
        fs::write(folder.join("Art/logo.svg"), b"first").unwrap();
        fs::write(folder.join(".env"), b"never copied").unwrap();
        fs::write(&single, b"invoice").unwrap();
        fs::write(docs.join("other.txt"), b"private").unwrap();
        let p = s.preview(&folder).unwrap();
        assert_eq!((p.files, p.folders, p.skipped, p.bytes), (1, 1, 1, 5));
        assert_eq!(s.preview(&single).unwrap().files, 1);
        let project = s.attach(&folder, "Studio").await;
        let file = s.attach(&single, "Bill.pdf").await;
        assert!(s.preview(&docs).is_err());
        assert!(s.preview(&folder.join("Art")).is_err());
        assert!(s.preview(&s.path).is_err());
        assert!(s.preview(&s.data()).is_err());
        assert!(s.preview(&single).is_err());
        let out = s.locations().await;
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(!out.items.iter().any(|i| i.selected));
        assert_eq!(out.items.len(), 4);
        assert!(!s.path.join("Bill.pdf").exists() && !s.path.join("Studio").exists());
        assert_eq!(s.read("/Studio/Art/logo.svg").await, b"first");
        assert_eq!(s.read("/Bill.pdf").await, b"invoice");
        fs::write(docs.join("tmp"), b"atomic save").unwrap();
        fs::rename(docs.join("tmp"), &single).unwrap();
        fs::rename(folder.join("Art"), folder.join("Shapes")).unwrap();
        assert!(s.locations().await.issues.is_empty());
        assert_eq!(s.read("/Studio/Shapes/logo.svg").await, b"first");
        assert_eq!(s.read("/Bill.pdf").await, b"atomic save");
        s.put("/Studio/Shapes/logo.svg", b"web version").await;
        s.put("/Bill.pdf", b"paid").await;
        s.mirror.db = Rc::new(Index::open(&s.data()).unwrap());
        assert!(s.locations().await.issues.is_empty());
        assert_eq!(fs::read(&single).unwrap(), b"paid");
        assert_eq!(
            fs::read(folder.join("Shapes/logo.svg")).unwrap(),
            b"web version"
        );
        let mut p = s.mirror.db.profile().unwrap().unwrap();
        p.locations
            .iter_mut()
            .find(|l| l.id == file)
            .unwrap()
            .paused = true;
        s.mirror.db.configure(&p).unwrap();
        fs::write(&single, b"not ready").unwrap();
        s.locations().await;
        assert_eq!(s.read("/Bill.pdf").await, b"paid");
        s.mirror.db.stop_location(file).unwrap();
        s.mirror.db.stop_location(project).unwrap();
        s.locations().await;
        assert_eq!(fs::read(&single).unwrap(), b"not ready");
        assert_eq!(s.read("/Bill.pdf").await, b"paid");
        assert!(!s.path.join("Bill.pdf").exists() && !s.path.join("Studio").exists());
    })
}
#[test]
fn external_safety_checks_reject_substitution_and_bind_deletion_decisions_to_one_root() {
    run_local(async {
        let s = Setup::new().await;
        let folder = s._tmp.path().join("Work");
        let file = s._tmp.path().join("solo.txt");
        fs::create_dir(&folder).unwrap();
        fs::write(&file, b"before").unwrap();
        let plan = s.preview(&file).unwrap();
        fs::write(&file, b"after").unwrap();
        assert!(
            crate::worker::locations::attach(
                &s.mirror.db,
                &s.mirror.space,
                s.data(),
                plan,
                "changed".into(),
                s.mac.sync.transfer()
            )
            .await
            .is_err()
        );
        fs::write(folder.join("a"), b"original").unwrap();
        let work = s.attach(&folder, "Work").await;
        let single = s.attach(&file, "solo.txt").await;
        assert!(s.locations().await.issues.is_empty());
        let moved = s._tmp.path().join("Moved");
        fs::rename(&folder, &moved).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("trap"), b"never uploaded").unwrap();
        s.put("/solo.txt", b"edited elsewhere").await;
        let out = s.locations().await;
        assert!(out.locations.contains_key(&work) && out.review.is_none());
        assert_eq!(s.read("/Work/a").await, b"original");
        assert!(s.other.node("/Work/trap").await.unwrap().is_none());
        assert_eq!(fs::read(&file).unwrap(), b"edited elsewhere");
        fs::remove_dir_all(&folder).unwrap();
        fs::rename(&moved, &folder).unwrap();
        fs::remove_file(folder.join("a")).unwrap();
        fs::remove_file(&file).unwrap();
        let r = s.locations().await.review.unwrap();
        assert_eq!(r.location, Some(work));
        assert_eq!(r.paths, ["Work/a"]);
        s.mirror.control.choice_location.set(r.location);
        s.mirror.control.choice.replace(Some((r.token, false)));
        let second = s.locations().await.review.unwrap();
        assert_eq!(fs::read(folder.join("a")).unwrap(), b"original");
        assert_eq!(second.location, Some(single));
        s.mirror.control.choice_location.set(second.location);
        s.mirror.control.choice.replace(Some((second.token, false)));
        s.locations().await;
        assert_eq!(fs::read(&file).unwrap(), b"edited elsewhere");
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(folder.join("a"), &file).unwrap();
        assert!(s.locations().await.locations.contains_key(&single));
        assert_eq!(s.read("/solo.txt").await, b"edited elsewhere");
        assert_eq!(fs::read(folder.join("a")).unwrap(), b"original");
    })
}
#[test]
fn external_conflict_keeps_the_local_edit_and_a_remote_root_removal_preserves_the_original() {
    run_local(async {
        let s = Setup::new().await;
        let file = s._tmp.path().join("one.txt");
        fs::write(&file, b"v1").unwrap();
        let id = s.attach(&file, "one.txt").await;
        s.locations().await;
        fs::write(&file, b"local").unwrap();
        s.put("/one.txt", b"web").await;
        s.locations().await;
        assert_eq!(fs::read(&file).unwrap(), b"web");
        let saved = fs::read_dir(s._tmp.path())
            .unwrap()
            .filter_map(|v| v.ok())
            .find(|v| v.file_name().to_string_lossy().contains("Mac conflict"))
            .unwrap();
        assert_eq!(fs::read(saved.path()).unwrap(), b"local");
        assert!(
            s.other
                .node(&format!("/{}", saved.file_name().to_string_lossy()))
                .await
                .unwrap()
                .is_none()
        );
        s.other
            .node("/one.txt")
            .await
            .unwrap()
            .unwrap()
            .delete()
            .await
            .unwrap();
        let out = s.locations().await;
        assert!(out.locations.contains_key(&id));
        assert_eq!(fs::read(&file).unwrap(), b"web");
        assert!(s.other.node("/one.txt").await.unwrap().is_none());
    })
}

#[test]
fn finder_enumeration_hydration_and_mutations_are_bound_to_the_observed_version() {
    use crate::finder::{Finder, Query};
    use serde_json::{Value, json};
    run_local(async {
        let s = Setup::new().await;
        s.put("/online.txt", b"only download on open").await;
        s.mac.flush().await;
        let finder = Finder::open(&s.data(), s.mac.sync.clone(), s.mirror.space.clone()).unwrap();
        let call = |q: Value, path: Option<PathBuf>| {
            let service = finder.clone();
            let t = s.mac.sync.transfer();
            async move {
                service
                    .run(serde_json::from_value(q).unwrap(), path, t)
                    .await
                    .unwrap()
            }
        };
        let anchor = call(json!({"op":"anchor"}), None).await;
        let page = call(json!({"op":"page","parent":ROOT}), None).await;
        let item = &page["items"][0];
        assert_eq!(item["name"], "online.txt");
        assert!(!s.path.join("online.txt").exists());
        let id = &item["id"];
        let version = &item["version"];
        let file = s._tmp.path().join("fetched");
        let fetch = json!({"op":"fetch","node":id,"version":version});
        let got = call(fetch.clone(), Some(file.clone())).await;
        assert_eq!(got["item"], *item);
        assert_eq!(fs::read(&file).unwrap(), b"only download on open");
        let old_write =
            json!({"op":"write","node":id,"version":version,"metadata":item["metadata"]});
        let new = s._tmp.path().join("edited");
        fs::write(&new, b"my edit").unwrap();
        let saved = call(old_write.clone(), Some(new.clone())).await;
        assert_ne!(saved["item"]["version"], *version);
        s.mac.flush().await;
        s.web.flush().await;
        assert_eq!(s.read("/online.txt").await, b"my edit");
        s.put("/online.txt", b"their edit").await;
        s.mac.flush().await;
        let other = s._tmp.path().join("other");
        fs::write(&other, b"another edit").unwrap();
        assert_eq!(call(old_write, Some(other.clone())).await["fault"], "stale");
        assert_eq!(
            call(fetch, Some(s._tmp.path().join("stale"))).await["fault"],
            "stale"
        );
        assert_eq!(s.read("/online.txt").await, b"their edit");
        let saved = call(json!({"op":"item","node":id}), None).await;
        let folder = call(
            json!({"op":"create","parent":ROOT,"name":"Stories","folder":true}),
            None,
        )
        .await;
        let dest = &folder["item"]["id"];
        let moved=call(json!({"op":"move","node":id,"parent":dest,"name":"draft.txt","metadata":saved["item"]["metadata"]}),None).await;
        assert_eq!(moved["item"]["id"], *id);
        assert_eq!(moved["item"]["name"], "draft.txt");
        let change = call(
            json!({"op":"changes","anchor":anchor["anchor"],"parent":ROOT}),
            None,
        )
        .await;
        assert_eq!(change["removed"], json!([id]));
        let create = json!({"op":"create","parent":dest,"name":"Plan.md","folder":false});
        let newfile = call(create.clone(), Some(new.clone())).await;
        assert_eq!(newfile["item"]["size"], 7);
        let taken = json!({"op":"create","parent":dest,"name":"DRAFT.txt","folder":false});
        assert_eq!(call(taken, Some(other)).await["fault"], "collision");
        let delete = json!({"op":"delete","node":dest,"metadata":folder["item"]["metadata"]});
        assert_eq!(call(delete, None).await["fault"], "stale");
        call(json!({"op":"pin","nodes":[dest],"on":true}), None).await;
        let pinned = call(json!({"op":"item","node":id}), None).await;
        assert_eq!(pinned["item"]["pinned"], true);
        s.mac.flush().await;
        s.web.flush().await;
        assert_eq!(s.read("/Stories/Plan.md").await, b"my edit");
        let before = call(json!({"op":"item","node":dest}), None).await;
        s.put("/Stories/remote.txt", b"someone else's work").await;
        s.mac.flush().await;
        let delete = json!({"op":"delete","node":dest,"metadata":before["item"]["metadata"]});
        assert_eq!(call(delete, None).await["fault"], "stale");
        assert_eq!(
            call(json!({"op":"page","parent":dest}), None).await["items"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        let current = call(json!({"op":"item","node":dest}), None).await;
        let remove = json!({"op":"delete","node":dest,"metadata":current["item"]["metadata"]});
        assert_eq!(call(remove, None).await, json!({}));
        assert_eq!(
            call(json!({"op":"item","node":id}), None).await["fault"],
            "missing"
        );
        assert!(
            s.mirror
                .space
                .directory()
                .await
                .unwrap()
                .trash_roots()
                .await
                .unwrap()
                .iter()
                .any(|node| node.name == "Stories")
        );
        let cancelled = s.mac.sync.transfer();
        cancelled.cancel();
        let request = Query::Create {
            parent: ROOT,
            name: "Cancelled.txt".into(),
            folder: false,
            source: None,
        };
        assert!(finder.run(request, Some(new), cancelled).await.is_err());
        assert!(
            s.mirror
                .space
                .node("/Cancelled.txt")
                .await
                .unwrap()
                .is_none()
        );
    })
}

#[test]
fn explicit_dotfile_does_not_grant_hidden_siblings_and_failed_attach_cleans_up() {
    run_local(async {
        let s = Setup::new().await;
        let dir = s._tmp.path().join("Config");
        fs::create_dir(&dir).unwrap();
        let path = dir.join(".editorconfig");
        fs::write(&path, b"root = true").unwrap();
        fs::write(dir.join(".other"), b"private sibling").unwrap();
        let cancelled = s.mac.sync.transfer();
        cancelled.cancel();
        let plan = s.preview(&path).unwrap();
        assert!(
            crate::worker::locations::attach(
                &s.mirror.db,
                &s.mirror.space,
                s.data(),
                plan,
                "editorconfig".into(),
                cancelled
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        s.attach(&path, "editorconfig").await;
        let out = s.locations().await;
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert_eq!(out.items.len(), 1);
        let location = s.mirror.db.profile().unwrap().unwrap().locations.remove(0);
        let root = Root::open(location.binding.clone()).unwrap();
        assert!(root.absent(".other").is_err());
        assert!(root.absent("../Data").is_err());
        s.put("/editorconfig", b"updated").await;
        s.locations().await;
        assert_eq!(fs::read(&path).unwrap(), b"updated");
        assert_eq!(fs::read(dir.join(".other")).unwrap(), b"private sibling");
        s.mirror.db.stop_location(location.id).unwrap();
        root.release().unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    })
}

#[test]
fn collaborative_text_is_editable_offline_and_preserves_web_data_after_restart() {
    use fsync_client::document::{Edit, Style};
    run_local(async {
        let mut s = Setup::new().await;
        let doc = s.other.doc("/Journal").await.unwrap();
        doc.edit(&[
            Edit::Splice {
                at: 0,
                delete: 0,
                insert: "Field 🗂 notes".into(),
            },
            Edit::Format {
                start: 0,
                end: 5,
                style: Style::Bold,
                enabled: true,
            },
            Edit::Field {
                key: "owner".into(),
                value: Some("Robin".into()),
            },
            Edit::InsertItem {
                at: 0,
                value: "Draft".into(),
            },
        ])
        .await
        .unwrap();
        let out = s.settle().await;
        let id = doc.node().id();
        assert!(
            out.items
                .iter()
                .any(|i| i.id == id && i.local && i.document())
        );
        let path = s.path.join("Journal.txt");
        assert_eq!(fs::read_to_string(&path).unwrap(), "Field 🗂 notes");
        assert!(!s.path.join("Journal").exists());

        s.mac.net.set_offline(true);
        let staging = s.path.join("atomic-save");
        fs::write(&staging, "Field 🗂 notes today").unwrap();
        fs::rename(staging, &path).unwrap();
        let pass = s.mirror.run().await.unwrap();
        assert!(pass.issues.is_empty(), "{:?}", pass.issues);
        assert!(pass.more);
        assert!(s.mac.sync.status().pending_batches > 0);
        drop(s.mirror);
        doc.edit(&[Edit::Splice {
            at: 0,
            delete: 0,
            insert: "New ".into(),
        }])
        .await
        .unwrap();
        s.web.flush().await;
        s.mac = s.mac.restart(&s.env).await;
        s.mac.net.set_offline(false);
        let db = Rc::new(Index::open(&s._tmp.path().join("Data")).unwrap());
        let root = Root::open(db.profile().unwrap().unwrap().binding.unwrap()).unwrap();
        s.mirror = Mirror {
            root,
            db,
            sync: s.mac.sync.clone(),
            space: s.mac.sync.space(HOME).await.unwrap(),
            control: Rc::default(),
        };
        s.settle().await;
        let merged = doc.read().await.unwrap();
        assert_eq!(merged.text(), "New Field 🗂 notes today");
        assert_eq!(fs::read_to_string(&path).unwrap(), merged.text());
        assert!(
            merged
                .runs
                .iter()
                .any(|r| r.text.contains("Field") && r.styles.contains(&Style::Bold))
        );
        assert_eq!(merged.fields["owner"], "Robin");
        assert_eq!(merged.items, ["Draft"]);
        // Local byte edits during a remote metadata change must not
        // overwrite that metadata, or become a plain binary file.
        fs::write(&path, "New Field 🗂 notes today!").unwrap();
        doc.edit(&[Edit::Field {
            key: "status".into(),
            value: Some("Published".into()),
        }])
        .await
        .unwrap();
        s.settle().await;
        let edited = doc.read().await.unwrap();
        assert_eq!(edited.text(), "New Field 🗂 notes today!");
        assert_eq!(edited.fields["status"], "Published");
        assert_eq!(edited.items, ["Draft"]);
        assert!(s.other.node("/Journal.txt").await.unwrap().is_none());
        let before = s.mirror.db.activity().unwrap().len();
        s.settle().await;
        assert_eq!(s.mirror.db.activity().unwrap().len(), before);
    })
}

#[test]
fn collaborative_aliases_do_not_shadow_ordinary_text_files() {
    use fsync_client::document::Edit;
    run_local(async {
        let s = Setup::new().await;
        let doc = s.other.doc("/Plan").await.unwrap();
        doc.edit(&[Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Agenda".into(),
        }])
        .await
        .unwrap();
        s.put("/Plan.txt", b"Ordinary file").await;
        let out = s.settle().await;
        let alias = out.items.iter().find(|i| i.document()).unwrap();
        assert_ne!(alias.path, "Plan.txt");
        assert!(alias.path.ends_with(".txt"));
        assert_eq!(fs::read(s.path.join("Plan.txt")).unwrap(), b"Ordinary file");
        assert_eq!(fs::read(s.path.join(&alias.path)).unwrap(), b"Agenda");
        fs::write(s.path.join(&alias.path), "Agenda updated").unwrap();
        s.settle().await;
        assert_eq!(doc.read().await.unwrap().text(), "Agenda updated");
        assert_eq!(s.read("/Plan.txt").await, b"Ordinary file");
        fs::rename(s.path.join(&alias.path), s.path.join("Summary.txt")).unwrap();
        s.settle().await;
        assert_eq!(
            s.other.node("/Summary.txt").await.unwrap().unwrap().id(),
            doc.node().id()
        );
        assert_eq!(
            fs::read(s.path.join("Summary.txt")).unwrap(),
            b"Agenda updated"
        );
    })
}
