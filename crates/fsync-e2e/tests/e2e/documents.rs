//! Draft 0.3 §§6.7, 6.8, 8.4 and 13.1, with native stores and a real server.
use std::time::Duration;

use fsync_client::{
    Delivery, Error, KeyChoice, NodeKind, ProtoErrorCode, Role,
    document::{Content, Edit, Style},
};
use fsync_e2e::{DeviceOpts, Matcher, TestEnv, calls, eventually, run_local};
use fsync_proto::op::OpPlain;

use crate::sharing::opts;
use crate::util::capture;

fn splice(at: usize, delete: usize, insert: &str) -> Edit {
    Edit::Splice {
        at,
        delete,
        insert: insert.to_owned(),
    }
}

fn original() -> Vec<Edit> {
    vec![
        splice(0, 0, "海🌅ça"),
        Edit::Format {
            start: 0,
            end: 2,
            style: Style::Bold,
            enabled: true,
        },
        Edit::Field {
            key: "author".into(),
            value: Some("Ana".into()),
        },
        Edit::InsertItem {
            at: 0,
            value: "old".into(),
        },
    ]
}

fn assert_original(content: &Content) {
    assert_eq!(content.text(), "海🌅ça");
    assert_eq!(content.runs[0].text, "海🌅");
    assert_eq!(content.runs[0].styles, [Style::Bold]);
    assert!(content.runs[1].styles.is_empty());
    assert_eq!(content.fields.len(), 1);
    assert_eq!(content.fields["author"], "Ana");
    assert_eq!(content.items, ["old"]);
}

#[test]
fn edit_tag_restore_offline_restart_and_keep_peer() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let device = env
            .account(
                &env.person("draft@example.org"),
                "Author",
                DeviceOpts::http_only(),
            )
            .await;
        let space = device.sync.space("writing").await.unwrap();
        device.flush().await;
        let sid = space.id();
        let before = space.log().read(0, 16).await.unwrap().through;
        device.net.set_offline(true);
        let doc = space.doc("/notes/Plan").await.unwrap();
        let id = doc.node().id();
        let folder = space.node("/notes").await.unwrap().unwrap();
        assert!(folder.create_document("Plan").await.is_err());
        assert!(folder.create_document("bad/name").await.is_err());
        assert!(folder.document().await.is_err());
        assert_eq!(space.doc("/notes/Plan").await.unwrap().node().id(), id);
        assert_eq!(
            space
                .directory()
                .await
                .unwrap()
                .entry(id)
                .await
                .unwrap()
                .kind,
            NodeKind::Document
        );
        assert_eq!(doc.read().await.unwrap(), Content::default());
        let empty = space.pending().await.unwrap().len();
        assert!(
            doc.edit(&[splice(0, 0, "partial"), splice(100, 0, "bad")])
                .await
                .is_err()
        );
        assert_eq!(space.pending().await.unwrap().len(), empty);
        let first = doc.edit(&original()).await.unwrap();
        let saved = doc.read().await.unwrap();
        assert_original(&saved);
        assert_eq!(saved.frontier, first);
        assert_eq!(first.len(), 1);
        assert!(doc.tag("  ").await.is_err());
        doc.tag("First draft").await.unwrap();
        assert!(doc.tag("First draft").await.is_err());
        let later = doc
            .edit(&[
                splice(0, 4, "A private replacement"),
                Edit::Field {
                    key: "author".into(),
                    value: None,
                },
                Edit::Field {
                    key: "new".into(),
                    value: Some("field".into()),
                },
                Edit::DeleteItem { at: 0 },
                Edit::InsertItem {
                    at: 0,
                    value: "new".into(),
                },
            ])
            .await
            .unwrap();
        doc.tag("Second draft").await.unwrap();
        assert_eq!(doc.at_tag("First draft").await.unwrap(), saved);
        assert_eq!(doc.read().await.unwrap().text(), "A private replacement");
        drop((doc, folder, space));
        let device = device.restart(&env).await;
        let space = device.sync.space_by_id(sid).await.unwrap();
        let doc = space
            .node_by_id(id)
            .await
            .unwrap()
            .unwrap()
            .document()
            .await
            .unwrap();
        assert_eq!(doc.tags().await.unwrap(), ["First draft", "Second draft"]);
        assert_eq!(doc.read().await.unwrap().frontier, later);
        let restored = doc.restore("First draft").await.unwrap();
        assert_original(&doc.read().await.unwrap());
        assert_ne!(restored, first, "restore is a new change");
        assert_eq!(
            restored.keys().collect::<Vec<_>>(),
            first.keys().collect::<Vec<_>>()
        );
        let log = capture(&device.net, Matcher::append());
        let uploads = capture(&device.net, Matcher::call(calls::CHUNKS_PUT));
        device.net.set_offline(false);
        device.flush().await;
        assert!(space.pending().await.unwrap().is_empty());
        assert_original(&doc.read().await.unwrap());
        crate::util::assert_profile(
            &space,
            log.borrow().iter().chain(uploads.borrow().iter()),
            &[
                b"First draft",
                b"Second draft",
                b"A private replacement",
                "海🌅ça".as_bytes(),
            ],
        );
        let page = space.log().read(before, 32).await.unwrap();
        let mut saved_ids = Vec::new();
        for row in page.entries {
            if let [op, meta] = row.batch.ops.as_slice()
                && let OpPlain::Snapshot(p) = &op.plain
                && matches!(meta.plain, OpPlain::Meta)
            {
                saved_ids.push(p.manifest_id);
            }
        }
        assert_eq!(saved_ids.len(), 2);
        assert_ne!(saved_ids[0], saved_ids[1]);
        assert_eq!(
            doc.at_tag("Second draft").await.unwrap().text(),
            "A private replacement"
        );
    });
}

#[test]
fn concurrent_unicode_inserts_merge_at_the_editors_frontier() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let a = env
            .account(&env.person("merge@example.org"), "A", DeviceOpts::default())
            .await;
        let sa = a.sync.space("scripts").await.unwrap();
        let da = sa.doc("/plan").await.unwrap();
        let base = da.edit(&[splice(0, 0, "α🌍Z")]).await.unwrap();
        a.flush().await;
        let b = env
            .second_device(&a, "B", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let sb = b.sync.space("scripts").await.unwrap();
        b.flush().await;
        let db = sb.doc("/plan").await.unwrap();
        assert_eq!(db.read().await.unwrap().frontier, base);
        a.net.set_offline(true);
        b.net.set_offline(true);
        da.edit_at(&base, &[splice(2, 0, "A")]).await.unwrap();
        db.edit_at(&base, &[splice(2, 0, "β")]).await.unwrap();
        a.net.set_offline(false);
        a.flush().await;
        b.net.set_offline(false);
        b.flush().await;
        a.flush().await;
        let merged = da.read().await.unwrap();
        assert_eq!(merged, db.read().await.unwrap());
        assert!(matches!(merged.text().as_str(), "α🌍AβZ" | "α🌍βAZ"));
        assert_eq!(merged.frontier.len(), 2);

        // The caller still displays the old text. A delayed edit must use its
        // coordinates, and return a cursor for the text that caller now sees.
        let next = da.edit_at(&base, &[splice(3, 0, "1")]).await.unwrap();
        assert_eq!(
            next.len(),
            2,
            "an intervening peer is absent from this editor's cursor"
        );
        da.edit_at(&next, &[splice(4, 0, "2")]).await.unwrap();
        assert!(da.read().await.unwrap().text().ends_with("Z12"));
        let mut impossible = base.clone();
        *impossible.values_mut().next().unwrap() += 1_000;
        assert!(
            da.edit_at(&impossible, &[splice(0, 0, "not accepted")])
                .await
                .is_err()
        );
        a.flush().await;
        b.flush().await;
        assert_eq!(da.read().await.unwrap(), db.read().await.unwrap());
        da.node().rename("renamed").await.unwrap();
        assert_eq!(
            sa.doc("/renamed").await.unwrap().node().id(),
            da.node().id()
        );
    });
}

#[test]
fn cold_device_recovers_named_versions_and_a_stale_editor_after_truncation() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let opts = DeviceOpts {
            compact_pages: true,
            ..DeviceOpts::default()
        };
        let writer = env
            .account(&env.person("journal@example.org"), "Writer", opts.clone())
            .await;
        let s = writer.sync.space("journal").await.unwrap();
        let doc = s.doc("/entry").await.unwrap();
        doc.edit(&original()).await.unwrap();
        doc.tag("Day one").await.unwrap();
        let outline = s.doc("/outline").await.unwrap();
        outline.edit(&[splice(0, 0, "Day")]).await.unwrap();
        writer.flush().await;
        let stale = env
            .second_device(
                &writer,
                "Offline",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
                KeyChoice::Primary,
            )
            .await;
        let ss = stale.sync.space("journal").await.unwrap();
        stale.flush().await;
        let away = ss.doc("/entry").await.unwrap();
        let mobile_outline = ss.doc("/outline").await.unwrap();
        let base = away.read().await.unwrap();
        assert_original(&base);
        stale.net.set_offline(true);
        let queued = away.edit(&[splice(4, 0, " offline")]).await.unwrap();
        let old_peer = queued
            .keys()
            .find(|p| !base.frontier.contains_key(p))
            .unwrap();
        // Unlike a standalone edit, these updates have stable operation IDs
        // referenced by a later queued tag. Preserve the tag's exact frontier.
        mobile_outline.edit(&[splice(3, 0, " two")]).await.unwrap();
        mobile_outline.edit(&[splice(7, 0, "!")]).await.unwrap();
        let tagged = mobile_outline.read().await.unwrap();
        mobile_outline.tag("Offline").await.unwrap();
        outline.edit(&[splice(0, 0, "Next: ")]).await.unwrap();
        doc.edit(&[splice(0, 0, "Today ")]).await.unwrap();
        writer.flush().await;
        s.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        writer.flush().await;
        let cold = env
            .second_device(&writer, "Cold", opts, KeyChoice::Primary)
            .await;
        let fresh = cold.sync.space("journal").await.unwrap();
        cold.flush().await;
        assert!(cold.net.count(calls::CHECKPOINTS) > 0);
        assert!(fresh.log().read(0, 16).await.unwrap().base > 0);
        let copy = fresh.doc("/entry").await.unwrap();
        assert_eq!(copy.read().await.unwrap().text(), "Today 海🌅ça");
        assert_original(&copy.at_tag("Day one").await.unwrap());
        stale.net.set_offline(false);
        stale.flush().await;
        writer.flush().await;
        cold.flush().await;
        let all = copy.read().await.unwrap();
        assert_eq!(all.text(), "Today 海🌅ça offline");
        assert!(
            !all.frontier.contains_key(old_peer),
            "stale unsigned edits are reissued"
        );
        assert_eq!(all, away.read().await.unwrap());
        assert_eq!(all, doc.read().await.unwrap());
        let merged = fresh.doc("/outline").await.unwrap();
        assert_eq!(merged.read().await.unwrap().text(), "Next: Day two!");
        assert_eq!(merged.at_tag("Offline").await.unwrap(), tagged);
        copy.restore("Day one").await.unwrap();
        cold.flush().await;
        writer.flush().await;
        assert_original(&doc.read().await.unwrap());
    });
}

#[test]
fn cancelled_dependency_preserves_exportable_document_copy() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("recovery@example.org"),
                "Owner",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        let space = owner.sync.space("recovery").await.unwrap();
        let doc = space.doc("/pending").await.unwrap();
        owner.flush().await;
        owner.net.set_offline(true);
        doc.edit(&original()).await.unwrap();
        doc.edit(&[splice(4, 0, " draft")]).await.unwrap();
        let queued = space.pending().await.unwrap();
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[1].staged_files, 1);
        let expected = doc.read().await.unwrap();
        let first = queued[0].intent;
        let dependent = queued[1].intent;
        owner
            .sync
            .discard_pending_write(space.id(), first)
            .await
            .unwrap();
        assert!(matches!(doc.read().await, Err(Error::InvalidArgument(_))));
        owner.net.set_offline(false);
        let _ = owner.try_flush().await;
        assert!(space.pending().await.unwrap()[0].blocked.is_some());
        let safe = owner
            .sync
            .pending_document(space.id(), dependent)
            .await
            .unwrap();
        assert_eq!(safe, expected);
        let export = owner
            .sync
            .export_pending_files(space.id(), dependent)
            .await
            .unwrap();
        assert_eq!(export[0].0, "pending.document.json");
        assert_eq!(
            serde_json::from_slice::<Content>(&export[0].1).unwrap(),
            expected
        );
        owner
            .sync
            .discard_pending_write(space.id(), dependent)
            .await
            .unwrap();
        assert!(
            owner
                .sync
                .pending_document(space.id(), dependent)
                .await
                .is_err()
        );
        let copy = space.doc("/conflict copy").await.unwrap();
        copy.edit(&safe.copy_edits()).await.unwrap();
        owner.flush().await;
        assert_eq!(copy.read().await.unwrap().runs, expected.runs);
        assert_eq!(doc.read().await.unwrap(), Content::default());
    });
}

#[test]
fn queued_snapshots_and_even_an_empty_base_draft_cannot_cross_a_history_break() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("guest@example.org"),
                "Guest",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86_400));
        let space = owner.sync.space("handover").await.unwrap();
        let doc = space.doc("/plan").await.unwrap();
        doc.edit(&[splice(0, 0, "old private plan")]).await.unwrap();
        doc.edit(&[splice(0, 16, "new plan")]).await.unwrap();
        space.doc("/empty").await.unwrap();
        owner.flush().await;
        let stale = env
            .second_device(
                &owner,
                "Offline",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
                KeyChoice::Primary,
            )
            .await;
        let local = stale.sync.space("handover").await.unwrap();
        stale.flush().await;
        let old_plan = local.doc("/plan").await.unwrap();
        let empty = local.doc("/empty").await.unwrap();
        assert_eq!(old_plan.read().await.unwrap().text(), "new plan");
        stale.net.set_offline(true);

        // The new member can see the latest text. This queued snapshot carries
        // the entire prior history and must never be rewrapped into that epoch.
        old_plan.tag("Before invite").await.unwrap();
        // The update has no prior dependencies. Loro alone would accept it.
        empty
            .edit(&[splice(0, 0, "unpublished notes")])
            .await
            .unwrap();
        let queued = local.pending().await.unwrap();
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[0].staged_files, 0);
        assert_eq!(queued[1].staged_files, 1);

        let invite = space
            .share(
                "/",
                opts(
                    &guest.person.email,
                    Role::Reader,
                    false,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        let sid = guest.sync.accept_invite(&invite.link, None).await.unwrap();
        assert_eq!(sid, space.id());
        let visible = eventually(
            &[&owner, &guest],
            "reader sees the fresh document",
            || async {
                let target = guest.sync.space_by_id(sid).await.ok()?;
                let copy = target.doc("/plan").await.ok()?;
                (copy.read().await.ok()?.text() == "new plan").then_some(copy)
            },
        )
        .await;

        stale.net.set_offline(false);
        stale.flush().await;
        let conflicts = local.pending().await.unwrap();
        assert_eq!(conflicts.len(), queued.len());
        for (head, item) in conflicts.iter().zip(&queued) {
            assert_eq!(head.intent, item.intent);
            assert_eq!(
                head.blocked,
                Some(ProtoErrorCode::Other("document_conflict".into()))
            );
            if item.staged_files == 1 {
                assert_eq!(empty.read().await.unwrap(), Content::default());
                let draft = stale.sync.pending_document(sid, item.intent).await.unwrap();
                assert_eq!(draft.text(), "unpublished notes");
            }
        }
        assert!(old_plan.tags().await.unwrap().is_empty());
        assert_eq!(empty.read().await.unwrap(), Content::default());

        // A new snapshot and edit can sync before the user has chosen what
        // to do with the previous private drafts.
        empty.tag("New start").await.unwrap();
        empty.edit(&[splice(0, 0, "shared notes")]).await.unwrap();
        stale.flush().await;
        guest.flush().await;
        let fresh = guest
            .sync
            .space_by_id(sid)
            .await
            .unwrap()
            .doc("/empty")
            .await
            .unwrap();
        assert_eq!(fresh.tags().await.unwrap(), ["New start"]);
        assert_eq!(fresh.at_tag("New start").await.unwrap(), Content::default());
        assert_eq!(fresh.read().await.unwrap().text(), "shared notes");
        assert!(visible.tags().await.unwrap().is_empty());
        assert_eq!(local.pending().await.unwrap(), conflicts);
        assert_eq!(
            stale
                .sync
                .pending_document(sid, queued[1].intent)
                .await
                .unwrap()
                .text(),
            "unpublished notes"
        );
        for item in queued {
            stale
                .sync
                .discard_pending_write(sid, item.intent)
                .await
                .unwrap();
        }
        assert!(local.pending().await.unwrap().is_empty());
    })
}

fn quiet() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::default()
    }
}

// The server can accept a signed append after another writer changed the tree.
// Stop the first attempt after signing but before the request reaches it.
async fn pause_append(device: &fsync_e2e::TestDevice, space: &fsync_client::Space) -> u64 {
    device.net.on_request(Matcher::append(), |_| {
        Some(fsync_e2e::Pre::Fail(fsync_client::TransportError::Broken(
            "dropped append".into(),
        )))
    });
    assert!(space.flush().await.is_err());
    let pending = space.pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, "sent");
    pending[0].intent
}

#[test]
fn signed_appends_to_a_promoted_subtree_retain_both_file_and_document_drafts() {
    run_local(promoted_drafts(true));
}

#[test]
fn rejected_compact_appends_to_a_promoted_subtree_retain_drafts() {
    run_local(promoted_drafts(false));
}

async fn promoted_drafts(staged_uploads: bool) {
    use crate::util::{put, read};
    use fsync_client::Event;
    let env = TestEnv::default_env().await;
    let owner = env
        .account(&env.person("promote-owner@example.org"), "Owner", quiet())
        .await;
    let guest = env
        .account(&env.person("promote-guest@example.org"), "Guest", quiet())
        .await;
    env.advance(Duration::from_secs(31 * 86400));
    let mut editor = env
        .second_device(
            &owner,
            "Editor",
            DeviceOpts {
                staged_uploads,
                ..quiet()
            },
            KeyChoice::Primary,
        )
        .await;
    for file in [false, true] {
        let parent = owner
            .sync
            .space(if file { "files" } else { "documents" })
            .await
            .unwrap();
        if file {
            put(&parent, "/plan", b"base").await;
        } else {
            parent
                .doc("/plan")
                .await
                .unwrap()
                .edit(&[splice(0, 0, "base")])
                .await
                .unwrap();
        }
        owner.flush().await;
        editor.flush().await;
        let local = editor.sync.space_by_id(parent.id()).await.unwrap();
        if file {
            put(&local, "/plan", b"important file").await;
        } else {
            local
                .doc("/plan")
                .await
                .unwrap()
                .edit(&[splice(0, 0, "important ")])
                .await
                .unwrap();
        }
        let id = pause_append(&editor, &local).await;
        let inv = parent
            .share(
                "/plan",
                opts(
                    &guest.person.email,
                    Role::Writer,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        owner.flush().await;
        let mut events = editor.sync.events();
        editor.net.clear_rules();
        editor.sync.flush().await.unwrap();
        let pending = local.pending().await.unwrap();
        assert_eq!(
            pending.len(),
            1,
            "the signed change was unreachable after promotion"
        );
        assert_eq!(pending[0].intent, id);
        assert_eq!(
            pending[0].blocked,
            Some(ProtoErrorCode::Other(
                if staged_uploads {
                    "write_conflict"
                } else if file {
                    "destination_moved"
                } else {
                    "document_conflict"
                }
                .into()
            ))
        );
        assert_eq!(pending[0].staged_files, 1);
        assert!(local.flush().await.is_err());
        let events: Vec<_> = std::iter::from_fn(|| events.try_next()).collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event,Event::WriteBlocked {intent,..} if *intent == id))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event,Event::WriteCommitted {intent,..} if *intent == id))
        );
        drop(local);
        editor = editor.restart(&env).await;
        let local = editor.sync.space_by_id(parent.id()).await.unwrap();
        let child = editor.sync.space_by_id(inv.space_id).await.unwrap();
        if file {
            assert_eq!(read(&child, "/").await.unwrap(), b"base");
        } else {
            assert_eq!(
                child.doc("/").await.unwrap().read().await.unwrap().text(),
                "base"
            );
        }
        // Retry does not re-sign an acknowledged operation or reuse its counter.
        let attempts = editor.net.count(calls::LOG_APPEND) + editor.net.count(calls::COMMIT);
        editor.sync.retry_blocked().await.unwrap();
        editor.sync.flush().await.unwrap();
        assert_eq!(
            (editor.net.count(calls::LOG_APPEND) + editor.net.count(calls::COMMIT)),
            attempts
        );
        editor.net.set_offline(true);
        let exports = editor
            .sync
            .export_pending_files(parent.id(), id)
            .await
            .unwrap();
        if file {
            assert_eq!(exports[0].1, b"important file");
        } else {
            assert_eq!(
                serde_json::from_slice::<Content>(&exports[0].1)
                    .unwrap()
                    .text(),
                "important base"
            );
        }
        editor.net.set_offline(false);
        local.mkdir("/unrelated").await.unwrap();
        editor.sync.flush().await.unwrap();
        owner.flush().await;
        assert!(parent.node("/unrelated").await.unwrap().is_some());
        local.cancel_pending(id).await.unwrap();
        assert!(local.pending().await.unwrap().is_empty());
        local.mkdir("/later").await.unwrap();
        editor.flush().await;
        owner.flush().await;
        assert!(parent.node("/later").await.unwrap().is_some());
    }
}

#[test]
fn signed_edits_exceeding_the_merged_limit_are_exportable_after_restart() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(&env.person("merge-limit@example.org"), "Owner", quiet())
            .await;
        let space = owner.sync.space("Large").await.unwrap();
        let doc = space.doc("/notes").await.unwrap();
        owner.flush().await;
        let editor = env
            .second_device(&owner, "Editor", quiet(), KeyChoice::Primary)
            .await;
        editor.flush().await;
        let local = editor.sync.space_by_id(space.id()).await.unwrap();
        let mine = "m".repeat(275_000);
        let theirs = "t".repeat(275_000);
        local
            .doc("/notes")
            .await
            .unwrap()
            .edit(&[splice(0, 0, &mine)])
            .await
            .unwrap();
        let id = pause_append(&editor, &local).await;
        doc.edit(&[splice(0, 0, &theirs)]).await.unwrap();
        owner.flush().await;
        editor.net.clear_rules();
        editor.sync.flush().await.unwrap();
        drop(local);
        let editor = editor.restart(&env).await;
        let local = editor.sync.space_by_id(space.id()).await.unwrap();
        assert_eq!(
            editor
                .sync
                .pending_document(space.id(), id)
                .await
                .unwrap()
                .text(),
            mine
        );
        assert_eq!(
            local
                .doc("/notes")
                .await
                .unwrap()
                .read()
                .await
                .unwrap()
                .text(),
            theirs
        );
        let pending = local.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].blocked,
            Some(ProtoErrorCode::Other("write_conflict".into()))
        );
        local.checkpoint_now().await.unwrap();
        local.cancel_pending(id).await.unwrap();
        assert!(local.pending().await.unwrap().is_empty());
    });
}

/// Foreground sync must report a local stop, even with an empty outbox.
#[test]
fn a_document_can_resume_after_local_memory_pressure() {
    local_document_stop(false);
}

#[test]
fn a_document_can_resume_after_an_engine_failure() {
    local_document_stop(true);
}

fn local_document_stop(engine: bool) {
    run_local(async move {
        let env = TestEnv::default_env().await;
        let a = env
            .account(
                &env.person("fold@example.org"),
                "A",
                DeviceOpts::http_only(),
            )
            .await;
        let sa = a.sync.space("notes").await.unwrap();
        let healthy = a.sync.space("photos").await.unwrap();
        let doc = sa.doc("/test").await.unwrap();
        doc.edit(&[splice(0, 0, "before")]).await.unwrap();
        a.flush().await;
        let b = env
            // No concurrent poll may consume the edit before the budget
            // takes effect. Only the explicit flush below drives B.
            .second_device(
                &a,
                "B",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
                KeyChoice::Primary,
            )
            .await;
        b.flush().await;
        let sb = b.sync.space_by_id(sa.id()).await.unwrap();
        let copy = sb.doc("/test").await.unwrap();
        assert_eq!(copy.read().await.unwrap().text(), "before");
        let other = b.sync.space_by_id(healthy.id()).await.unwrap();
        doc.edit(&[splice(6, 0, " and after")]).await.unwrap();
        healthy.mkdir("/summer").await.unwrap();
        a.flush().await;
        assert_eq!(b.sync.status().pending_batches, 0);
        if engine {
            let panic = fsync_document::test_engine_panic();
            let stopped = b.try_flush().await;
            drop(panic);
            assert!(matches!(stopped, Err(Error::DocumentEngine)), "{stopped:?}");
            assert!(b.sync.status().document_errors.contains(&sb.id()));
            assert!(b.sync.status().waiting_for_memory.is_empty());
        } else {
            let limited = fsync_document::test_memory_budget(64);
            let stopped = b.try_flush().await;
            drop(limited);
            assert!(matches!(stopped, Err(Error::DocumentMemory)), "{stopped:?}");
            assert!(b.sync.status().waiting_for_memory.contains(&sb.id()));
        }
        assert_eq!(other.list("/").await.unwrap().len(), 1);
        assert!(b.sync.status().faulted.is_empty());
        assert_eq!(copy.read().await.unwrap().text(), "before");
        b.flush().await;
        assert_eq!(copy.read().await.unwrap().text(), "before and after");
        assert!(b.sync.status().waiting_for_memory.is_empty());
        assert!(b.sync.status().document_errors.is_empty());
    });
}
