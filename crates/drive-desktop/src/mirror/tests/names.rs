//! Names are reused all the time: atomic saves, backups, replacements and
//! swaps. None of them may stop the mirror, lose bytes or need an index reset.
use super::*;
use crate::disk::child;

impl Setup {
    /// Run until nothing is left to do, keeping whatever is reported.
    pub(super) async fn rest(&self) -> Outcome {
        for _ in 0..90 {
            self.web.flush().await;
            self.mac.flush().await;
            let out = match self.mirror.run().await {
                Err(Error::Changed) => continue,
                out => out.expect("scan"),
            };
            if out.waiting {
                tokio::time::sleep(Duration::from_millis(200)).await;
            } else if !out.more {
                self.mac.flush().await;
                self.web.flush().await;
                return out;
            }
        }
        panic!("no convergence")
    }
    async fn quiet(&self) -> Outcome {
        let out = self.rest().await;
        assert!(out.issues.is_empty(), "issues: {:?}", out.issues);
        assert!(out.review.is_none(), "review: {:?}", out.review);
        self.same().await;
        out
    }
    pub(super) async fn id(&self, path: &str) -> NodeId {
        self.other.node(path).await.unwrap().expect(path).id()
    }
    async fn move_web(&self, id: NodeId, dir: &str, name: &str) {
        let parent = self.id(dir).await;
        let item = self.other.node_by_id(id).await.unwrap().unwrap();
        item.relocate(parent, name).await.unwrap();
    }
    async fn trash_web(&self, path: &str) {
        let item = self.other.node(path).await.unwrap().unwrap();
        item.delete().await.unwrap();
        self.web.flush().await;
    }
    fn move_mac(&self, from: &str, to: &str) {
        fs::rename(self.path.join(from), self.path.join(to)).unwrap();
    }
    pub(super) fn write(&self, path: &str, text: &str) {
        fs::write(self.path.join(path), text).unwrap();
    }
    fn text(&self, path: &str) -> String {
        fs::read_to_string(self.path.join(path)).expect(path)
    }
    /// Contents by path on disk, without the private directory.
    fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        fn walk(dir: &std::path::Path, at: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if name.starts_with('.') {
                    continue;
                }
                let path = child(at, &name);
                if entry.file_type().unwrap().is_dir() {
                    out.insert(path.clone(), None);
                    walk(&entry.path(), &path, out);
                } else {
                    out.insert(path, Some(fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.path, "", &mut out);
        out
    }
    async fn cloud_tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let cloud = Cloud::read(
            &self.web.sync,
            &self.other,
            &Selection::default(),
            &BTreeMap::new(),
        )
        .await
        .unwrap();
        let mut out = BTreeMap::new();
        for item in cloud.items.values() {
            let body = if item.folder() {
                None
            } else {
                Some(self.read(&format!("/{}", item.path)).await)
            };
            out.insert(item.path.clone(), body);
        }
        out
    }
    async fn same(&self) {
        assert_eq!(self.tree(), self.cloud_tree().await);
        let bases = self.mirror.db.bases().unwrap();
        let paths: BTreeSet<_> = bases.values().map(|b| &b.path).collect();
        assert_eq!(paths.len(), bases.len());
        assert!(paths.into_iter().eq(self.tree().keys()));
    }
    fn recovered(&self) -> Vec<String> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.path.join(".drive-local/Recovered")).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                out.push(fs::read_to_string(path).unwrap());
            }
        }
        out.sort();
        out
    }
    pub(super) fn reopen(&mut self) {
        let db = Rc::new(Index::open(&self.data()).unwrap());
        let root = Root::open(db.profile().unwrap().unwrap().binding.unwrap()).unwrap();
        self.mirror = Mirror {
            root,
            db,
            sync: self.mac.sync.clone(),
            space: self.mirror.space.clone(),
            control: Rc::default(),
        };
    }
    /// Two items whose random IDs sort in the requested order.
    async fn pair(&self, reverse: bool, names: [&str; 2]) -> [NodeId; 2] {
        self.put("/first", b"").await;
        self.put("/second", b"").await;
        let mut ids = [self.id("/first").await, self.id("/second").await];
        ids.sort();
        if reverse {
            ids.reverse();
        }
        for (id, name) in ids.into_iter().zip(names) {
            self.move_web(id, "/", name).await;
            self.put(&format!("/{name}"), name.as_bytes()).await;
        }
        ids
    }
}

#[test]
fn a_name_freed_in_drive_can_be_reused_in_finder() {
    run_local(async {
        for folder in [false, true] {
            for both in [false, true] {
                let s = Setup::new().await;
                if folder {
                    s.put("/draft/a", b"draft").await;
                    s.put("/report/a", b"report").await;
                } else {
                    s.put("/draft", b"draft").await;
                    s.put("/report", b"report").await;
                }
                s.quiet().await;
                let id = s.id("/draft").await;
                s.trash_web("/report").await;
                if folder {
                    fs::remove_dir_all(s.path.join("report")).unwrap();
                }
                s.move_mac("draft", "report");
                if both {
                    s.move_web(id, "/", "report").await;
                }
                s.quiet().await;
                assert_eq!(s.id("/report").await, id);
                let file = if folder { "report/a" } else { "report" };
                assert_eq!(s.text(file), "draft");
                assert!(!s.path.join("draft").exists());
            }
        }
    })
}

#[test]
fn an_index_with_two_records_for_one_path_repairs_itself() {
    run_local(async {
        for gone in [false, true] {
            let mut s = Setup::new().await;
            s.put("/draft", b"draft").await;
            s.put("/report", b"report").await;
            s.quiet().await;
            let draft = s.id("/draft").await;
            let report = s.id("/report").await;
            if gone {
                // The state left behind by an earlier version.
                s.trash_web("/report").await;
                s.move_web(draft, "/", "report").await;
                s.move_mac("draft", "report");
            }
            let mut row = s.mirror.db.bases().unwrap()[&draft].clone();
            row.path = "report".into();
            s.mirror.db.record(&row, "").unwrap();
            s.reopen();
            s.write("report", "edited since");
            s.quiet().await;
            assert_eq!(s.text("report"), "edited since");
            assert_eq!(s.id("/report").await, if gone { draft } else { report });
            if !gone {
                assert_eq!(s.text("draft"), "draft");
            }
        }
    })
}

#[test]
fn replacing_a_file_in_drive_keeps_the_old_local_copy_recoverable() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/report.pdf", b"old").await;
        s.put("/report-v2.pdf", b"new").await;
        s.quiet().await;
        let id = s.id("/report-v2.pdf").await;
        s.trash_web("/report.pdf").await;
        s.move_web(id, "/", "report.pdf").await;
        s.quiet().await;
        assert_eq!(s.text("report.pdf"), "new");
        assert_eq!(s.recovered(), ["old"]);

        // The same with an edit that never reached Drive.
        s.put("/report-v3.pdf", b"newest").await;
        s.quiet().await;
        let id = s.id("/report-v3.pdf").await;
        s.write("report.pdf", "local edit");
        s.trash_web("/report.pdf").await;
        s.move_web(id, "/", "report.pdf").await;
        s.rest().await;
        s.quiet().await;
        assert_eq!(s.text("report.pdf"), "newest");
        assert!(
            s.tree()
                .values()
                .any(|v| v.as_deref() == Some(b"local edit"))
        );
    })
}

#[test]
fn moving_a_file_over_another_is_an_edit_and_a_deletion() {
    run_local(async {
        let s = Setup::new().await;
        for name in ["draft.txt", "final.txt", "a", "b", "c", "d", "e"] {
            s.put(&format!("/{name}"), name.as_bytes()).await;
        }
        s.quiet().await;
        let draft = s.id("/draft.txt").await;
        let last = s.id("/final.txt").await;
        s.move_mac("draft.txt", "final.txt");
        // A chain that ends in a replaced file.
        s.move_mac("b", "c");
        s.move_mac("a", "b");
        s.quiet().await;
        assert_eq!(s.id("/final.txt").await, last);
        assert_eq!(s.read("/final.txt").await, b"draft.txt");
        assert_eq!(s.read("/c").await, b"b");
        assert_eq!(s.read("/b").await, b"a");
        let trash = s.other.directory().await.unwrap();
        let trash = trash.trash_roots().await.unwrap();
        assert!(trash.iter().any(|n| n.id == draft));
        assert_eq!(trash.len(), 2);
    })
}

#[test]
fn moving_a_folder_over_a_deleted_one_waits_for_the_review() {
    run_local(async {
        for restore in [false, true] {
            let s = Setup::new().await;
            s.put("/draft/a", b"draft").await;
            s.put("/final/b", b"final").await;
            s.quiet().await;
            let id = s.id("/draft").await;
            fs::remove_dir_all(s.path.join("final")).unwrap();
            s.move_mac("draft", "final");
            let review = s.rest().await.review.expect("review");
            assert_eq!(review.paths, ["final"]);
            assert_eq!(s.read("/final/b").await, b"final");
            let choice = Some((review.token, !restore));
            s.mirror.control.choice.replace(choice);
            if restore {
                // Both folders are kept. The person picks another name.
                let out = s.rest().await;
                assert!(out.issues.iter().any(|i| i.path == "final"));
                assert_eq!(s.read("/final/b").await, b"final");
                s.move_mac("final", "other");
                s.quiet().await;
                assert_eq!(s.id("/other").await, id);
                assert_eq!(s.text("final/b"), "final");
            } else {
                s.quiet().await;
                assert_eq!(s.id("/final").await, id);
                assert_eq!(s.text("final/a"), "draft");
                assert!(s.other.node("/final/b").await.unwrap().is_none());
            }
        }
    })
}

#[test]
fn rename_chains_and_swaps_work_from_both_sides_in_any_id_order() {
    run_local(async {
        for reverse in [false, true] {
            for web in [false, true] {
                for swap in [false, true] {
                    let s = Setup::new().await;
                    let [a, b] = s.pair(reverse, ["a", "b"]).await;
                    s.quiet().await;
                    let steps: &[(NodeId, &str, &str)] = if swap {
                        &[(b, "b", "t"), (a, "a", "b"), (b, "t", "a")]
                    } else {
                        &[(b, "b", "c"), (a, "a", "b")]
                    };
                    for &(id, from, to) in steps {
                        if web {
                            s.move_web(id, "/", to).await;
                        } else {
                            s.move_mac(from, to);
                        }
                    }
                    // Content edited along the way follows its item.
                    if web {
                        s.write("a", "edited a");
                    } else {
                        s.put("/a", b"edited a").await;
                    }
                    s.quiet().await;
                    let last = if swap { "a" } else { "c" };
                    assert_eq!(s.id("/b").await, a);
                    assert_eq!(s.id(&format!("/{last}")).await, b);
                    assert_eq!(s.text("b"), "edited a");
                    assert_eq!(s.text(last), "b");
                }
            }
        }
    })
}

#[test]
fn both_sides_can_make_the_same_swap() {
    run_local(async {
        let s = Setup::new().await;
        s.put("/a/one", b"a").await;
        s.put("/b/one", b"b").await;
        s.quiet().await;
        let (a, b) = (s.id("/a").await, s.id("/b").await);
        for (id, from, to) in [(a, "a", "t"), (b, "b", "a"), (a, "t", "b")] {
            s.move_web(id, "/", to).await;
            s.move_mac(from, to);
        }
        s.quiet().await;
        assert_eq!((s.id("/b").await, s.id("/a").await), (a, b));
        assert_eq!(s.text("b/one"), "a");
        assert_eq!(
            fs::read_dir(s.path.join(".drive-local/Recovered"))
                .unwrap()
                .count(),
            0
        );
    })
}

#[test]
fn a_folder_can_trade_places_with_its_child() {
    run_local(async {
        for web in [false, true] {
            let s = Setup::new().await;
            s.put("/x/x/inner", b"inner").await;
            s.put("/x/outer", b"outer").await;
            s.quiet().await;
            let (outer, inner) = (s.id("/x").await, s.id("/x/x").await);
            if web {
                s.move_web(inner, "/", "t").await;
                s.move_web(outer, "/t", "x").await;
                s.move_web(inner, "/", "x").await;
            } else {
                s.move_mac("x/x", "t");
                s.move_mac("x", "t/x");
                s.move_mac("t", "x");
            }
            s.quiet().await;
            assert_eq!((s.id("/x").await, s.id("/x/x").await), (inner, outer));
            assert_eq!(s.text("x/inner"), "inner");
            assert_eq!(s.text("x/x/outer"), "outer");
        }
    })
}

#[test]
fn an_interrupted_swap_resumes_after_a_restart() {
    run_local(async {
        for web in [false, true] {
            // Stop after each step, before its record is written.
            for stop in 0..6 {
                let mut s = Setup::new().await;
                s.put("/a.txt", b"a").await;
                s.put("/b.txt", b"b").await;
                s.quiet().await;
                let (a, b) = (s.id("/a.txt").await, s.id("/b.txt").await);
                if web {
                    s.move_web(a, "/", "t").await;
                    s.move_web(b, "/", "a.txt").await;
                    s.move_web(a, "/", "b.txt").await;
                } else {
                    s.move_mac("a.txt", "t");
                    s.move_mac("b.txt", "a.txt");
                    s.move_mac("t", "b.txt");
                }
                for step in 0..=stop {
                    s.web.flush().await;
                    s.mac.flush().await;
                    let before = s.mirror.db.bases().unwrap();
                    s.mirror.run().await.unwrap();
                    if step == stop {
                        for base in before.values() {
                            s.mirror.db.record(base, "").unwrap();
                        }
                    }
                }
                s.reopen();
                s.quiet().await;
                assert_eq!(s.id("/a.txt").await, b);
                assert_eq!(s.id("/b.txt").await, a);
                assert_eq!(s.text("b.txt"), "a");
                assert_eq!(s.text("a.txt"), "b");
            }
        }
    })
}

#[test]
fn an_editor_that_keeps_backups_saves_the_same_item() {
    use fsync_client::document::Edit;
    run_local(async {
        let s = Setup::new().await;
        s.put("/code.c", b"one").await;
        let doc = s.other.doc("/Journal.txt").await.unwrap();
        let text = Edit::Splice {
            at: 0,
            delete: 0,
            insert: "one".into(),
        };
        doc.edit(&[text]).await.unwrap();
        s.rest().await;
        let id = s.id("/code.c").await;
        for text in ["two", "three", "four"] {
            for name in ["code.c", "Journal.txt"] {
                s.move_mac(name, &format!("{name}~"));
                s.write(name, text);
            }
            let out = s.rest().await;
            assert!(out.issues.is_empty(), "{:?}", out.issues);
        }
        assert_eq!(s.id("/code.c").await, id);
        assert_eq!(s.read("/code.c").await, b"four");
        assert_eq!(s.read("/code.c~").await, b"three");
        assert_eq!(s.id("/Journal.txt").await, doc.node().id());
        assert_eq!(doc.read().await.unwrap().text(), "four");
        assert_eq!(s.read("/Journal.txt~").await, b"three");
    })
}

#[test]
fn a_real_collision_is_reported_once_and_other_moves_continue() {
    run_local(async {
        let s = Setup::new().await;
        for name in ["a", "b", "other"] {
            s.put(&format!("/{name}"), name.as_bytes()).await;
        }
        s.quiet().await;
        let (a, b) = (s.id("/a").await, s.id("/b").await);
        // Someone renames a to c. This Mac already has a different c.
        s.move_web(a, "/", "c").await;
        s.write("c", "mine");
        // Two different renames of the same item.
        s.move_web(b, "/", "b-web").await;
        s.move_mac("b", "b-mac");
        s.move_mac("other", "renamed");
        let out = s.rest().await;
        assert!(out.issues.iter().any(|i| i.path == "c"));
        assert!(out.issues.iter().any(|i| i.path == "b-mac"));
        assert_eq!(s.read("/renamed").await, b"other");
        assert_eq!(s.text("c"), "mine");
        assert_eq!(s.text("a"), "a");
        let log = s.mirror.db.activity().unwrap().len();
        s.rest().await;
        assert_eq!(s.mirror.db.activity().unwrap().len(), log);
        // Following the advice resolves both.
        s.move_mac("c", "mine");
        s.move_mac("b-mac", "b-web");
        s.quiet().await;
        assert_eq!(s.text("c"), "a");
        assert_eq!(s.read("/mine").await, b"mine");
        assert_eq!(s.id("/b-web").await, b);
    })
}

/// Independent moves and deletions on both sides always settle. Whatever can't
/// be merged is reported, and every byte stays on this Mac or in Drive.
#[test]
fn random_moves_on_both_sides_settle_without_losing_content() {
    const FILES: [&str; 6] = ["d/a", "d/b", "e/a", "e/b", "a", "b"];
    const NAMES: [&str; 5] = ["a", "b", "c", "d", "e"];
    type Tree = BTreeMap<String, Option<Vec<u8>>>;
    struct Random(u64);
    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % n
        }
        /// An item and a new folder and name for it.
        fn step(&mut self, tree: &Tree) -> Option<(String, String, &'static str)> {
            let item = tree.keys().nth(self.below(tree.len().max(1)))?;
            let mut dirs = vec![""];
            dirs.extend(tree.iter().filter(|e| e.1.is_none()).map(|e| e.0.as_str()));
            let dir = dirs[self.below(dirs.len())];
            Some((item.clone(), dir.to_owned(), NAMES[self.below(5)]))
        }
    }
    run_local(async {
        // Every combination of the sides that move and may delete.
        for case in 0..6u64 {
            let s = Setup::new().await;
            let mut random = Random(case * 7919 + 1);
            for path in FILES {
                s.put(&format!("/{path}"), path.as_bytes()).await;
            }
            s.quiet().await;
            for step in 0..8 {
                let web = match case % 3 {
                    0 => true,
                    1 => false,
                    _ => step % 2 == 0,
                };
                let delete = case % 2 == 1 && random.below(3) == 0;
                let tree = if web { s.cloud_tree().await } else { s.tree() };
                let Some((item, dir, name)) = random.step(&tree) else {
                    break;
                };
                if web {
                    let id = s.id(&format!("/{item}")).await;
                    let node = s.other.node_by_id(id).await.unwrap().unwrap();
                    if delete {
                        node.delete().await.unwrap();
                    } else {
                        // Invalid moves are refused, as in the web app.
                        let _ = node.relocate(s.id(&format!("/{dir}")).await, name).await;
                    }
                } else if !delete {
                    let to = s.path.join(child(&dir, name));
                    if !to.exists() {
                        let _ = fs::rename(s.path.join(item), to);
                    }
                } else if tree[&item].is_none() {
                    fs::remove_dir_all(s.path.join(item)).unwrap();
                } else {
                    fs::remove_file(s.path.join(item)).unwrap();
                }
            }
            let mut out = s.rest().await;
            while let Some(review) = out.review.take() {
                let choice = Some((review.token, true));
                s.mirror.control.choice.replace(choice);
                out = s.rest().await;
            }
            if out.issues.is_empty() {
                s.same().await;
            } else {
                // Only changes on both sides can contradict each other.
                assert_eq!(case % 3, 2, "case {case}: {:?}", out.issues);
            }
            for name in s.tree().keys().chain(s.cloud_tree().await.keys()) {
                assert!(!name.contains("(moving"), "case {case}: {name}");
            }
            let trash = s.other.directory().await.unwrap();
            for item in trash.trash_roots().await.unwrap() {
                let node = s.other.node_by_id(item.id).await.unwrap().unwrap();
                let name = format!("restored {}", item.id.to_hex());
                node.restore_from_trash_as(&name).await.unwrap();
            }
            let mut kept: BTreeSet<_> = s
                .tree()
                .into_values()
                .chain(s.cloud_tree().await.into_values())
                .flatten()
                .collect();
            let mut dirs = vec![s.path.join(".drive-local/Recovered")];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        dirs.push(path);
                    } else {
                        kept.insert(fs::read(path).unwrap());
                    }
                }
            }
            // Deleting a file and moving another one to its name is an edit.
            // The deleted text is an earlier version of the same item.
            let cloud = Cloud::read(
                &s.web.sync,
                &s.other,
                &Selection::default(),
                &BTreeMap::new(),
            )
            .await
            .unwrap();
            for item in cloud.items.values().filter(|i| i.file()) {
                let node = s.other.node_by_id(item.id).await.unwrap().unwrap();
                for version in node.versions().await.unwrap() {
                    if matches!(version.kind, fsync_client::VersionKind::Content { .. }) {
                        let old = node.at(version.id).await.unwrap();
                        kept.insert(old.read_all().await.unwrap());
                    }
                }
            }
            for path in FILES {
                assert!(kept.contains(path.as_bytes()), "case {case} lost {path}");
            }
        }
    })
}
