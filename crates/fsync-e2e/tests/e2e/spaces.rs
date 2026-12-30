//! Namespaces, spaces, objects, the offline queue (C-20.3 E-08 .. E-11).

use std::collections::HashMap;

use fsync_client::{KeyChoice, MetaValue, PutOptions, PutSource};
use fsync_e2e::{Action, DeviceOpts, Matcher, TestEnv, calls, coverage, eventually, run_local};
use fsync_proto::api::{ChunkUpload, ReadRequest};
use fsync_proto::codec::{from_seq, from_slice};
use fsync_proto::log::Batch;

use crate::util::{capture, data, put, read};

const MIB: usize = 1 << 20;

/// C-20.3 E-08 `namespaces_and_usage_dedup`: spec 14.4/14.5 (effective namespace policy),
/// spec 5.4 / 10.4 (deduplication, usage counted once per chunk), C-10.2 (`chunks/have`).
#[test]
fn namespaces_and_usage_dedup() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env.account(&alice, "D1", DeviceOpts::default()).await;

        // Unknown namespace → protocol defaults, not verified, account-metered.
        let unknown = d
            .sync
            .namespace_info("org.example.unknown")
            .await
            .expect("namespace_info");
        assert!(!unknown.verified);
        assert!(!unknown.trusted);
        assert!(unknown.manifest.is_none());
        assert_eq!(
            serde_json::to_value(&unknown.retention).unwrap(),
            serde_json::to_value(fsync_proto::api::Retention::default()).unwrap()
        );

        // A configured namespace → its effective values (spec 8.5: versions none ⇒ trash 0).
        let ns = "org.example.configured";
        env.server
            .set_namespace_policy(
                ns,
                &serde_json::json!({"namespace": ns, "name": "Configured",
                    "retention": {"versions": "none", "trash_days": 3}})
                .to_string(),
            )
            .await;
        let info = d.sync.namespace_info(ns).await.expect("configured");
        assert!(info.verified);
        assert_eq!(
            info.manifest.as_ref().map(|m| m.name.as_str()),
            Some("Configured")
        );
        assert_eq!(
            serde_json::to_value(&info.retention).unwrap(),
            serde_json::json!({"versions": "none", "trash_days": 0})
        );

        // The same 3 MiB twice: the second upload sends only the new manifest.
        let uploads = capture(&d.net, Matcher::call(calls::CHUNKS_PUT));
        let batches = capture(&d.net, Matcher::append());
        let entries: std::rc::Rc<std::cell::RefCell<HashMap<Vec<u8>, usize>>> = Default::default();
        let e2 = entries.clone();
        d.net
            .on_http(Matcher::call(calls::KEYRING_GET), move |_, resp| {
                if resp.status == 200 {
                    for e in fsync_e2e::net::parse_entries(&resp.body) {
                        let n = e.len();
                        e2.borrow_mut().insert(e, n);
                    }
                }
                Action::Keep
            });
        let s = d.sync.space("music").await.expect("space");
        let bytes = data("dedup", 3 * MIB);
        put(&s, "/a.bin", &bytes).await;
        d.flush().await;
        let first: Vec<ChunkUpload> = uploads
            .borrow()
            .iter()
            .flat_map(|r| from_seq::<ChunkUpload>(&r.body).map(|x| x.expect("upload item")))
            .collect();
        assert!(first.len() >= 2, "data chunks and a manifest");
        let n_before = uploads.borrow().len();
        put(&s, "/b.bin", &bytes).await;
        d.flush().await;
        let second: Vec<ChunkUpload> = uploads.borrow()[n_before..]
            .iter()
            .flat_map(|r| from_seq::<ChunkUpload>(&r.body).map(|x| x.expect("upload item")))
            .collect();
        // Both profiles deduplicate content but assign each root manifest a fresh revision.
        assert_eq!(second.len(), 1, "only the manifest is uploaded again");
        assert!(first.iter().all(|c| c.chunk_id != second[0].chunk_id));
        assert!(d.net.count(calls::CHUNKS_HAVE) >= 2);

        // server.md table 55: usage = Σ ciphertext bytes of the unique chunks (counted once
        // per chunk ID, spec 10.4) + log batch bytes + keyring entry bytes.
        let mut unique: HashMap<_, usize> = HashMap::new();
        for c in first.iter().chain(&second) {
            unique.insert(c.chunk_id, c.ciphertext.0.len());
        }
        let chunk_bytes: u64 = unique.values().map(|v| *v as u64).sum();
        let mut logged: HashMap<Vec<u8>, usize> = HashMap::new();
        for r in batches.borrow().iter() {
            let batch = crate::util::batch_body(r);
            logged.insert(batch.to_vec(), batch.len());
        }
        let log_bytes: u64 = logged.values().map(|v| *v as u64).sum();
        let keyring_bytes: u64 = entries.borrow().values().map(|v| *v as u64).sum();
        assert_eq!(entries.borrow().len(), 2, "genesis + epoch 0");
        let expect = chunk_bytes + log_bytes + keyring_bytes;
        let usage = eventually(&[&d], "usage settles", || async {
            let u = d.sync.usage().await.ok()?;
            (u.account.used == expect && u.account.reserved == 0).then_some(u)
        })
        .await;
        assert_eq!(usage.account.used, expect);

        d.assert_called(coverage::E08);
    });
}

/// C-20.3 E-09 `create_and_find_space`: C-18.5 (space ID derived from the genesis and
/// equal to the response, keyring of 2 verified entries), C-11.4 (find by name).
#[test]
fn create_and_find_space() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d1 = env.account(&alice, "D1", DeviceOpts::default()).await;
        let created = capture(&d1.net, Matcher::call(calls::SPACE_CREATE));
        let resp_ids = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let r2 = resp_ids.clone();
        d1.net
            .on_http(Matcher::call(calls::SPACE_CREATE), move |_, resp| {
                let v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap_or_default();
                if let Some(id) = v["space_id"].as_str() {
                    r2.borrow_mut().push(id.to_string());
                }
                Action::Keep
            });
        let s = d1.sync.create_space("music").await.expect("create_space");
        assert_eq!(created.borrow().len(), 1);
        assert_eq!(resp_ids.borrow().as_slice(), [s.id().to_hex()]);
        let st = d1.sync.debug_state(s.id()).await.expect("state");
        assert_eq!(st.keyring_n, 1, "genesis + epoch 0 verified");
        d1.flush().await;
        let info = s.info().await.expect("info");
        assert_eq!(info.name.as_deref(), Some("music"));
        assert_eq!(info.namespace, fsync_e2e::env::NAMESPACE);
        assert!(info.fault.is_none());

        // D2 (holding the primary key) finds the same space by name.
        let d2 = env
            .second_device(&d1, "D2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s2 = d2.sync.space("music").await.expect("space by name");
        assert_eq!(s2.id(), s.id());
        assert!(d2.net.count(calls::SPACE_CREATE) == 0, "found, not created");
        let listed = d2.sync.spaces().await.expect("spaces");
        assert!(listed.iter().any(|i| i.space_id == s.id()));

        let mut all = d1.calls();
        all.extend(d2.calls());
        for c in coverage::E09 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-10 `put_read_roundtrip`: spec 5 (chunking, inline objects, manifests, edges),
/// C-10.1/C-10.2/C-10.4 (segment reads), spec 13.2 (`put` returns after the local part).
#[test]
fn put_read_roundtrip() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d1 = env
            .account(
                &alice,
                "D1",
                DeviceOpts {
                    staged_uploads: true,
                    ..DeviceOpts::default()
                },
            )
            .await;
        // D2 long-polls (C-15.4), so `GET .../log` is exercised whatever the timing: with
        // realtime on both devices every batch may arrive as a push.
        let d2 = env
            .second_device(
                &d1,
                "D2",
                DeviceOpts {
                    realtime: false,
                    ..DeviceOpts::default()
                },
                KeyChoice::Primary,
            )
            .await;
        let s = d1.sync.space("files").await.expect("space");

        let small = data("small", 1024);
        let mid = data("mid", 3 * MIB);
        let big = data("big", 64 * MIB);
        let n_small = put(&s, "/small.txt", &small).await;
        let uploads = capture(&d1.net, Matcher::call(calls::CHUNKS_PUT));
        d1.flush().await;
        let items: usize = uploads
            .borrow()
            .iter()
            .map(|r| from_seq::<ChunkUpload>(&r.body).count())
            .sum();
        assert_eq!(
            items, 1,
            "spec 5.2: a 1 KiB object is inline: only its manifest is uploaded"
        );
        put(&s, "/mid.bin", &mid).await;
        let opts = PutOptions {
            meta: vec![
                ("rating".into(), MetaValue::Int(5)),
                (
                    "tags".into(),
                    MetaValue::List(vec![MetaValue::Text("x".into())]),
                ),
            ],
            media_type: Some("application/x-test".into()),
            mtime_ms: Some(1_700_000_000_000),
        };
        s.put("/dir/big.bin", PutSource::Bytes(big.clone()), opts)
            .await
            .expect("put big");
        d1.flush().await;
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(n_small.read_all().await.unwrap(), small);

        // D2 reads everything.
        let s2 = d2.sync.space("files").await.expect("D2 space");
        assert_eq!(s2.id(), s.id());
        eventually(&[&d2], "D2 sees the big file", || async {
            s2.node("/dir/big.bin").await.ok().flatten()
        })
        .await;
        assert_eq!(read(&s2, "/small.txt").await.unwrap(), small);
        let nb = s2.node("/dir/big.bin").await.unwrap().unwrap();
        assert_eq!(
            nb.meta().get("rating").await.unwrap(),
            Some(MetaValue::Int(5))
        );
        assert_eq!(
            nb.meta().get("tags").await.unwrap(),
            Some(MetaValue::List(vec![MetaValue::Text("x".into())]))
        );
        let v = nb.versions().await.unwrap();
        match &v[0].kind {
            fsync_client::VersionKind::Content {
                size,
                media_type,
                mtime_ms,
                ..
            } => {
                assert_eq!(*size, big.len() as u64);
                assert_eq!(media_type, "application/x-test");
                assert_eq!(*mtime_ms, 1_700_000_000_000);
            }
            k => panic!("unexpected kind {k:?}"),
        }

        // A 100-byte range read at 1 MiB fetches segments only (C-10.4 step 4).
        let reads = capture(&d2.net, Matcher::call(calls::CHUNKS_READ));
        let served = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let sv = served.clone();
        let rule = d2
            .net
            .on_http(Matcher::call(calls::CHUNKS_READ), move |_, resp| {
                sv.set(sv.get() + resp.body.len());
                Action::Keep
            });
        let nm = s2.node("/mid.bin").await.unwrap().unwrap();
        let got = nm
            .read(Some((MIB as u64, MIB as u64 + 100)))
            .read_to_end()
            .await
            .expect("range read");
        assert_eq!(got, mid[MIB..MIB + 100]);
        let segment_reads: Vec<ReadRequest> = reads
            .borrow()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).expect("read request"))
            .collect();
        d2.net.remove(rule);
        // Every entry is the (whole) root manifest or a segment range of at most two
        // 64 KiB segments; no data chunk is fetched whole.
        let mut segment_entries = 0;
        for r in &segment_reads {
            for c in &r.chunks {
                if c.chunk_id.0 == r.manifest_id.0 {
                    assert!(c.first_segment.is_none() && c.last_segment.is_none());
                    continue;
                }
                let (Some(f), Some(l)) = (c.first_segment, c.last_segment) else {
                    panic!("a data chunk read whole: {segment_reads:?}");
                };
                assert!(l >= f && l - f <= 1, "{f}..={l}");
                segment_entries += 1;
            }
        }
        assert!(
            segment_entries >= 1,
            "segments requested: {segment_reads:?}"
        );
        let bytes = served.get();
        assert!(
            // Below chunker.md's minimum chunk size (256 KiB): no whole data chunk.
            bytes > 0 && bytes < 262_144,
            "ciphertext served for a 100-byte read: {bytes} B"
        );

        assert_eq!(read(&s2, "/mid.bin").await.unwrap(), mid);
        // The big file, read whole on D2.
        assert_eq!(nb.read_all().await.unwrap(), big);

        let mut all = d1.calls();
        all.extend(d2.calls());
        for c in coverage::E10 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-11 `offline_queue_restart_and_lost_ack`: spec 13.2 (durable offline queue),
/// C-16 (order, restart), C-17.1 (outcome unknown → identical resend), spec 6.4
/// (`device_seq` contiguous; the server deduplicates the resend).
#[test]
fn offline_queue_restart_and_lost_ack() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env
            .account(
                &alice,
                "D",
                DeviceOpts {
                    staged_uploads: true,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        let s = d.sync.space("q").await.expect("space");
        d.flush().await;
        let sid = s.id();
        let base = d.sync.debug_state(sid).await.unwrap();

        d.net.set_offline(true);
        put(&s, "/1", b"one").await;
        put(&s, "/2", b"two").await;
        let n3 = put(&s, "/3", &data("three", 200_000)).await;
        n3.meta()
            .set("k", MetaValue::Text("v".into()))
            .await
            .expect("meta");
        assert_eq!(s.pending().await.unwrap().len(), 4);

        // Restart while offline: the queue survives.
        drop((s, n3));
        let d = d.restart(&env).await;
        let s = d.sync.space_by_id(sid).await.expect("space after restart");
        assert_eq!(s.pending().await.unwrap().len(), 4);
        let posted = capture(&d.net, Matcher::call(calls::LOG_APPEND));
        d.net.set_offline(false);
        d.flush().await;
        assert!(s.pending().await.unwrap().is_empty());
        let batches: Vec<Batch> = posted
            .borrow()
            .iter()
            .map(|r| from_slice::<Batch>(&r.body).expect("batch"))
            .collect();
        let mut seqs: Vec<u64> = batches.iter().map(|b| b.device_seq).collect();
        seqs.dedup();
        assert_eq!(
            seqs,
            (base.device_seq + 1..=base.device_seq + 4).collect::<Vec<_>>(),
            "committed in order, device_seq contiguous"
        );
        let st = d.sync.debug_state(sid).await.unwrap();
        assert_eq!(st.seq, base.seq + 4);
        assert_eq!(read(&s, "/2").await.as_deref(), Some(&b"two"[..]));

        // Lose the response of one POST .../log: the identical bytes are resent and the
        // server keeps one batch. Until the resend, this device is served a consistent but
        // lagging view (summary and log at the old position, as a replica that has not seen
        // the commit), so the resend is not pre-empted by catching up.
        let lag: std::rc::Rc<std::cell::Cell<Option<u64>>> = Default::default();
        let mut n = 0;
        let l2 = lag.clone();
        let st0 = st.clone();
        d.net
            .on_http(Matcher::call(calls::LOG_APPEND), move |_, _| {
                n += 1;
                if n == 1 {
                    l2.set(Some(st0.seq));
                    Action::Drop
                } else {
                    l2.set(None);
                    Action::Done
                }
            });
        let (l3, head0) = (lag.clone(), st.head);
        d.net
            .on_http(Matcher::call(calls::SPACE_GET), move |_, resp| {
                if let Some(seq0) = l3.get()
                    && let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body)
                {
                    v["seq"] = serde_json::json!(seq0);
                    v["head"] = serde_json::json!(head0.to_hex());
                    resp.body = serde_json::to_vec(&v).unwrap();
                }
                Action::Keep
            });
        let l4 = lag.clone();
        d.net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                if let Some(seq0) = l4.get() {
                    fsync_e2e::net::mutate_log_records_raw(resp, |recs| {
                        recs.retain(|r| r.seq <= seq0)
                    });
                }
                Action::Keep
            });
        let posted = capture(&d.net, Matcher::call(calls::LOG_APPEND));
        put(&s, "/4", b"four").await;
        d.flush().await;
        let bodies: Vec<Vec<u8>> = posted.borrow().iter().map(|r| r.body.clone()).collect();
        assert!(bodies.len() >= 2, "resent after the lost response");
        assert!(
            bodies.iter().all(|b| *b == bodies[0]),
            "identical resend (C-17.1)"
        );
        let st2 = d.sync.debug_state(sid).await.unwrap();
        assert_eq!(st2.seq, st.seq + 1, "one batch in the log");
        assert_eq!(st2.device_seq, st.device_seq + 1);
    });
}

#[test]
fn native_download_selection_publishes_each_revision_atomically() {
    use fsync_client_native::{FileMode, save_files};
    run_local(async {
        let env = TestEnv::default_env().await;
        let person = env.person("files@example.org");
        let device = env
            .account(&person, "desktop", DeviceOpts::http_only())
            .await;
        let space = device.sync.space("downloads").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut files = vec![];
        let mut contents = vec![];
        for i in 0..15 {
            let name = format!("part-{i}");
            let bytes = data(
                &name,
                match i {
                    0 => 0,
                    10 => MIB,
                    _ => 64_000,
                },
            );
            files.push((
                put(&space, &format!("/{name}"), &bytes).await,
                dir.path().join(name),
            ));
            contents.push(bytes);
        }
        device.flush().await;
        let duplicates = [files[0].clone(), files[0].clone()];
        assert!(save_files(duplicates, FileMode::Replace).await.is_err());
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
        let written = save_files(files.clone(), FileMode::CreateNew)
            .await
            .unwrap();
        assert_eq!(
            written,
            contents.iter().map(|b| b.len() as u64).sum::<u64>()
        );
        for ((_, path), bytes) in files.iter().zip(&contents) {
            assert!(std::fs::read(path).unwrap() == *bytes);
        }
        std::fs::write(&files[0].1, b"local").unwrap();
        assert!(
            save_files(files.clone(), FileMode::CreateNew)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&files[0].1).unwrap(), b"local");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), files.len());
    });
}

#[test]
fn directory_changes_cover_pending_and_confirmed_edits_or_request_a_rescan() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env
            .account(
                &alice,
                "Mac",
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let s = d.sync.space("Files").await.unwrap();
        let other = d
            .sync
            .space("Other")
            .await
            .unwrap()
            .directory()
            .await
            .unwrap();
        let empty = s.directory().await.unwrap();
        assert_eq!(empty.changed_node_ids(&empty, 0), Some(vec![]));
        assert_eq!(empty.changed_node_ids(&other, 5), None);

        let left = s.mkdir("/Left").await.unwrap();
        let right = s.mkdir("/Right").await.unwrap();
        let file = put(&s, "/Left/report", b"draft").await;
        d.flush().await;
        let before = s.directory().await.unwrap();
        let mut ids = vec![left.id(), right.id(), file.id()];
        ids.sort();
        assert_eq!(before.changed_node_ids(&empty, 2), None);
        assert_eq!(before.changed_node_ids(&empty, 3), Some(ids.clone()));
        assert_eq!(empty.changed_node_ids(&before, 3), Some(ids));

        // Both the previous and the replacement listing key identify one file.
        file.relocate(right.id(), "draft").await.unwrap();
        let pending = s.directory().await.unwrap();
        assert_eq!(pending.changed_node_ids(&before, 1), Some(vec![file.id()]));
        assert_eq!(before.changed_node_ids(&pending, 1), Some(vec![file.id()]));
        d.flush().await;
        let moved = s.directory().await.unwrap();
        assert_eq!(moved.changed_node_ids(&before, 1), Some(vec![file.id()]));

        right.delete().await.unwrap();
        d.flush().await;
        let deleted = s.directory().await.unwrap();
        assert_eq!(deleted.changed_node_ids(&moved, 1), Some(vec![right.id()]));
        assert_eq!(deleted.changed_node_ids(&before, 1), None);
        s.checkpoint_now().await.unwrap();
        let rebased = s.directory().await.unwrap();
        assert!(rebased.same_state(&deleted).await.unwrap());
        assert_eq!(rebased.changed_node_ids(&before, 3), None);
    });
}

#[test]
fn checked_folder_changes_refuse_a_stale_listing() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env
            .account(
                &alice,
                "Mac",
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let space = d.sync.space("Files").await.unwrap();
        let folder = space.mkdir("/Pictures").await.unwrap();
        let first = space.directory().await.unwrap();
        let (trip, original) = folder
            .create_file_streaming_with_version(
                "Trip",
                PutSource::Bytes(vec![1, 2, 3]),
                Default::default(),
            )
            .await
            .unwrap();
        let edited = trip
            .write_if_current(
                original,
                PutSource::Bytes(vec![4, 5, 6]),
                Default::default(),
            )
            .await
            .unwrap();
        assert_ne!(original, edited);
        assert_eq!(
            trip.at(original).await.unwrap().read_all().await.unwrap(),
            [1, 2, 3]
        );
        let old = space.directory().await.unwrap();
        assert!(
            !space
                .trash_if_current(&first, &[folder.id()])
                .await
                .unwrap()
        );
        assert!(
            !folder
                .relocate_if_current(fsync_tree::ROOT, "Photos", &first)
                .await
                .unwrap()
        );
        assert!(space.node("/Pictures/Trip").await.unwrap().is_some());
        assert!(
            folder
                .relocate_if_current(fsync_tree::ROOT, "Photos", &old)
                .await
                .unwrap()
        );
        d.flush().await;
        assert!(!space.trash_if_current(&old, &[folder.id()]).await.unwrap());
        let current = space.directory().await.unwrap();
        let other = d.sync.space("Other").await.unwrap();
        assert!(
            other
                .trash_if_current(&current, &[folder.id()])
                .await
                .is_err()
        );
        // A later invalid target rolls back the full selection.
        assert!(
            space
                .trash_if_current(&current, &[folder.id(), fsync_tree::ROOT])
                .await
                .is_err()
        );
        assert!(space.node("/Photos/Trip").await.unwrap().is_some());
        assert!(
            space
                .trash_if_current(&current, &[folder.id()])
                .await
                .unwrap()
        );
        d.flush().await;
        assert!(space.node("/Photos/Trip").await.unwrap().is_none());
        folder.undelete().await.unwrap();
        assert_eq!(
            space
                .node("/Photos/Trip")
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            vec![4, 5, 6]
        );
    });
}
