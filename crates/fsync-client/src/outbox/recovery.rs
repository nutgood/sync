use crate::objects::tests::{data, setup};
use crate::testing::flows::second_device;
use crate::{PutSource, Space};
use pollster::block_on;

fn put(space: &Space, path: &str, bytes: &[u8]) {
    block_on(space.put(path, PutSource::Bytes(bytes.to_vec()), Default::default())).unwrap();
}

#[test]
fn promotion_blocks_offline_create_and_edit_before_signing() {
    let email = "queued@example.org";
    let (server, a, space) = setup(email);
    put(&space, "/F/sub/existing", b"before");
    block_on(a.flush()).unwrap();
    let b = second_device(&server, &a, email);
    let root = block_on(space.node("/F")).unwrap().unwrap();
    put(&space, "/F/sub/new", b"created");
    put(&space, "/F/sub/existing", b"edited");
    block_on(crate::membership::promote::promote(
        &b.inner,
        space.id(),
        root.id(),
    ))
    .unwrap();
    let cell = a.inner.space_cell(&space.id()).unwrap();
    for bytes in [b"created".as_slice(), b"edited"] {
        // Exercise a direct worker flush with no prior catch-up.
        block_on(super::flush_space(
            &a.inner,
            &cell,
            &mut crate::retry::Backoff::new(),
        ))
        .unwrap();
        let row = block_on(super::intents(&a.inner, &space.id()))
            .unwrap()
            .remove(0);
        assert_eq!(row.blocked.as_deref(), Some("destination_moved"));
        assert!(super::recovery_only(&row));
        assert!(row.signed.is_none());
        assert_eq!(
            block_on(a.export_pending_files(space.id(), row.id)).unwrap()[0].1,
            bytes
        );
        block_on(a.discard_pending_write(space.id(), row.id)).unwrap();
    }
}

#[test]
fn deleted_ancestor_blocks_nested_creation() {
    let email = "deleted@example.org";
    let (server, a, space) = setup(email);
    block_on(space.mkdir("/F/sub")).unwrap();
    block_on(a.flush()).unwrap();
    let b = second_device(&server, &a, email);
    put(&space, "/F/sub/deeper/new", b"offline");
    let remote = block_on(b.space_by_id(space.id())).unwrap();
    block_on(block_on(remote.node("/F")).unwrap().unwrap().delete()).unwrap();
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let writes = block_on(a.pending_writes()).unwrap();
    assert_eq!(
        writes[0].1.blocked.as_ref().unwrap().as_str(),
        "destination_unreachable"
    );
}

#[test]
fn revoked_member_can_export_and_discard_staged_chunks() {
    let (server, owner, space) = setup("owner@example.org");
    let (member, shared) =
        crate::invites::tests::join(&server, &owner, &space, "writer@example.org");
    let bytes = data(5, 500_000);
    put(&shared, "/draft", &bytes);
    let crate::account::AccountStatus::Ready { account_id, .. } = member.account_status() else {
        panic!()
    };
    block_on(space.remove_member(account_id)).unwrap();
    block_on(member.flush()).unwrap();
    assert!(
        !member
            .inner
            .space_cell(&shared.id())
            .unwrap()
            .rec()
            .followed
    );
    let writes = block_on(member.pending_writes()).unwrap();
    assert_eq!(writes.len(), 1);
    let (id, write) = &writes[0];
    assert_eq!(*id, shared.id());
    assert_eq!(
        block_on(member.export_pending_files(*id, write.intent)).unwrap(),
        vec![("draft".into(), bytes)]
    );
    block_on(member.discard_pending_write(*id, write.intent)).unwrap();
    assert!(block_on(member.pending_writes()).unwrap().is_empty());
}

#[test]
fn cannot_discard_unknown_outcome() {
    let (_, a, space) = setup("sent@example.org");
    block_on(space.mkdir("/folder")).unwrap();
    let cell = a.inner.space_cell(&space.id()).unwrap();
    let intent = block_on(space.pending()).unwrap()[0].intent;
    block_on(super::sign_intent(&a.inner, &cell, intent)).unwrap();
    assert!(matches!(
        block_on(a.discard_pending_write(space.id(), intent)),
        Err(crate::Error::InvalidArgument(_))
    ));
    assert_eq!(block_on(space.pending()).unwrap()[0].state, "sent");
}

#[test]
fn revoked_folder_creation_stops_at_refused_pull() {
    let (server, owner, space) = setup("owner2@example.org");
    let (member, shared) =
        crate::invites::tests::join(&server, &owner, &space, "writer2@example.org");
    block_on(shared.mkdir("/draft")).unwrap();
    let crate::account::AccountStatus::Ready { account_id, .. } = member.account_status() else {
        panic!()
    };
    block_on(space.remove_member(account_id)).unwrap();
    block_on(member.flush()).unwrap();
    let writes = block_on(member.pending_writes()).unwrap();
    assert_eq!(writes[0].1.state, "blocked");
    block_on(member.discard_pending_write(shared.id(), writes[0].1.intent)).unwrap();
}

#[test]
fn move_to_new_folder_and_edit_in_one_batch() {
    let (_, a, space) = setup("move@example.org");
    let mut tx = space.tx();
    let file =
        block_on(tx.put("/old/file", PutSource::Bytes(vec![1]), Default::default())).unwrap();
    block_on(tx.mkdir("/new")).unwrap();
    block_on(tx.move_to(file.id(), "/new")).unwrap();
    block_on(tx.put("/new/file", PutSource::Bytes(vec![2]), Default::default())).unwrap();
    block_on(tx.commit()).unwrap();
    block_on(a.flush()).unwrap();
    assert!(block_on(a.pending_writes()).unwrap().is_empty());
    assert_eq!(
        block_on(space.node("/new/file")).unwrap().unwrap().id(),
        file.id()
    );
}

#[test]
fn staged_stream_handles_empty_files_and_interruption() {
    let (_, a, space) = setup("recovery@drive.invalid");
    put(&space, "/empty", b"");
    put(&space, "/draft", &data(7, 600_000));
    let writes = block_on(a.pending_writes()).unwrap();
    assert_eq!(writes[0].1.staged_files, 1);
    assert_eq!(
        block_on(a.export_pending_files(space.id(), writes[0].1.intent)).unwrap(),
        vec![("empty".to_owned(), vec![])]
    );
    let id = writes[1].1.intent;
    let result = block_on(a.stream_pending_files(space.id(), id, async |_, chunk| {
        if chunk.is_empty() {
            Ok(())
        } else {
            Err(crate::Error::Offline)
        }
    }));
    assert!(matches!(result, Err(crate::Error::Offline)));
    assert_eq!(
        block_on(a.export_pending_files(space.id(), id)).unwrap(),
        vec![("draft".to_owned(), data(7, 600_000))]
    );
}

#[test]
fn a_space_stays_usable_while_a_staged_file_is_copied() {
    let (_, a, space) = setup("copying@drive.invalid");
    put(&space, "/draft", &data(7, 600_000));
    let id = block_on(a.pending_writes()).unwrap()[0].1.intent;
    let mut made = false;
    let mut size = 0;
    block_on(a.stream_pending_files(space.id(), id, async |_, chunk| {
        if !made {
            space.mkdir("/meanwhile").await?;
            made = true;
        }
        size += chunk.len();
        Ok(())
    }))
    .unwrap();
    assert_eq!(size, 600_000);
    assert_eq!(block_on(a.pending_writes()).unwrap().len(), 2);
    // A write that disappears halfway never looks like a complete copy.
    let result = block_on(a.stream_pending_files(space.id(), id, async |_, chunk| {
        if chunk.is_empty() {
            a.discard_pending_write(space.id(), id).await?;
        }
        Ok(())
    }));
    assert!(matches!(result, Err(crate::Error::NotFound)), "{result:?}");
}

#[test]
fn scoped_flush_is_independent_of_unrelated_outboxes() {
    let (_, a, space) = setup("scope@drive.invalid");
    let other = block_on(a.space("different")).unwrap();
    put(&other, "/later", b"offline");
    let pending = block_on(other.pending()).unwrap();
    assert!(pending.iter().any(|p| p.staged_files > 0));
    for i in 0..18 {
        put(&space, &format!("/file-{i}"), b"new");
    }
    block_on(space.flush()).unwrap();
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert_eq!(block_on(other.pending()).unwrap(), pending);
}

#[test]
fn scoped_flush_returns_on_first_offline_append() {
    let (server, _, space) = setup("offline@drive.invalid");
    block_on(space.mkdir("/pending")).unwrap();
    let before = server.log_len(&space.id());
    let start = server.clock.now.get();
    server.set_break_after(|req| {
        req.url.ends_with("/log") && req.method == crate::host::Method::Post
    });
    assert!(matches!(
        block_on(space.flush()),
        Err(crate::Error::Offline)
    ));
    assert_eq!(block_on(space.pending()).unwrap()[0].state, "sent");
    assert_eq!(server.clock.now.get(), start);
    server.set_break_after(|_| false);
    block_on(space.flush()).unwrap();
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert_eq!(server.log_len(&space.id()), before + 1);
}

#[test]
fn removed_device_can_export_its_own_staged_bytes_after_reopen() {
    use crate::store::memory::MemoryStore;
    use crate::testing::flows::{open, server, signed_up};

    let host = server();
    let store = MemoryStore::new();
    let email = "export@example.org";
    let old = open(&host, &store, email, "laptop");
    signed_up(&old);
    let space = block_on(old.create_space("files")).unwrap();
    block_on(old.flush()).unwrap();
    let body = data(14, 700_000);
    put(&space, "/work.bin", &body);
    put(&space, "/draft.txt", b"draft");
    block_on(crate::account::wipe_identity(&old.inner)).unwrap();
    drop((space, old));

    let removed = open(&host, &store, email, "laptop");
    assert!(block_on(removed.devices().removed()).unwrap());
    assert_eq!(removed.account_status(), crate::AccountStatus::NoAccount);
    let writes = block_on(removed.pending_writes()).unwrap();
    assert_eq!(writes.len(), 2);
    let mut recovered = Vec::new();
    for (space, row) in writes {
        recovered.extend(block_on(removed.export_pending_files(space, row.intent)).unwrap());
    }
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[0].0, "work.bin");
    assert_eq!(recovered[0].1, body);
    assert_eq!(recovered[1], ("draft.txt".into(), b"draft".to_vec()));
}

/// The server may have this write already. Without its answer, this device
/// still has the only copy it knows of.
#[test]
fn removed_device_can_export_an_unconfirmed_write() {
    let (server, a, space) = setup("unconfirmed@drive.invalid");
    let body = data(15, 700_000);
    put(&space, "/work.bin", &body);
    server.set_break_after(|req| {
        req.url.ends_with("/log") && req.method == crate::host::Method::Post
    });
    assert!(block_on(space.flush()).is_err());
    let row = block_on(space.pending()).unwrap().remove(0);
    assert_eq!(row.state, "sent");
    block_on(crate::account::wipe_identity(&a.inner)).unwrap();
    assert_eq!(
        block_on(a.export_pending_files(space.id(), row.intent)).unwrap(),
        vec![("work.bin".to_owned(), body)]
    );
}

/// An HTTP rejection arrives after a parallel catch-up has already
/// committed. Exercise the response handler with its pre-request copy.
#[test]
fn late_rejection_cannot_resurrect_or_requeue_a_settled_write() {
    use crate::log::receipts::Receipts;
    use crate::store::{put_rec, table};
    use fsync_proto::{ErrorCode, Problem};
    for expired in [false, true] {
        let (_, sync, space) = setup("receipt@example.org");
        let s = space.id();
        put(&space, "/draft", b"saved");
        let cell = sync.inner.space_cell(&s).unwrap();
        let id = block_on(space.pending()).unwrap()[0].intent;
        block_on(super::sign_intent(&sync.inner, &cell, id)).unwrap();
        let original = block_on(super::load_intent(&sync.inner, &s, id))
            .unwrap()
            .unwrap();
        let signed = original.signed.as_ref().unwrap();
        let mut receipts = Receipts::default();
        let mut b = crate::host::WriteBatch::default();
        let mut rec = cell.rec();
        if expired {
            block_on(receipts.expire(&sync.inner, &mut b, s, &mut rec, original.clone())).unwrap();
        } else {
            block_on(receipts.confirm(&sync.inner, &mut b, s, &original, rec.seq + 1)).unwrap();
        }
        put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
        block_on(sync.inner.db.commit(b)).unwrap();
        *cell.rec.borrow_mut() = rec;
        block_on(receipts.finish(&sync.inner, s)).unwrap();
        let before = block_on(super::intents(&sync.inner, &s)).unwrap();
        assert_eq!(before.len(), usize::from(expired));
        for code in [
            ErrorCode::QuotaExceeded,
            ErrorCode::MissingChunk,
            ErrorCode::InvalidRequest,
            ErrorCode::NotWriter,
            ErrorCode::StaleKeyring,
            ErrorCode::BadDeviceSeq,
        ] {
            let result = block_on(super::handle_append_error(
                &sync.inner,
                &cell,
                original.clone(),
                signed,
                crate::Error::server(Problem::new(code, "late response")),
                &mut super::Retries::default(),
                &mut crate::retry::Backoff::new(),
            ))
            .unwrap();
            assert!(result.is_none());
            assert_eq!(block_on(super::intents(&sync.inner, &s)).unwrap(), before);
        }
        if expired {
            assert_eq!(
                block_on(sync.export_pending_files(s, id)).unwrap()[0].1,
                b"saved"
            );
        }
    }
}

#[test]
fn expired_maintenance_never_waits_for_user_recovery() {
    use crate::log::receipts::Receipts;
    use crate::store::{BreakDuty, Derivative, epoch_key, put_rec, table};
    use fsync_proto::ids::{NodeTag, VersionId};
    for kind in ["preview", "discard", "rewrap"] {
        let (server, sync, space) = setup("duty@example.org");
        let s = space.id();
        if kind == "discard" {
            let folder = block_on(space.mkdir("/example")).unwrap();
            put(&space, "/example/to-remove", b"previous");
            block_on(folder.delete()).unwrap();
            let plan = block_on(space.plan_trash(&[folder.id()])).unwrap();
            server.set_intercept(|req| {
                (req.method == crate::host::Method::Post && req.url.ends_with("/log")).then(|| {
                    crate::testing::flows::problem_resp(fsync_proto::ErrorCode::Unavailable)
                })
            });
            assert!(block_on(space.discard_trash(plan)).is_err());
        } else {
            block_on(space.mkdir("/example")).unwrap();
        }
        let cell = sync.inner.space_cell(&s).unwrap();
        let id = block_on(space.pending()).unwrap()[0].intent;
        block_on(super::sign_intent(&sync.inner, &cell, id)).unwrap();
        let mut row = block_on(super::load_intent(&sync.inner, &s, id))
            .unwrap()
            .unwrap();
        match kind {
            "discard" => assert!(row.discard_base_head.is_some()),
            "preview" => {
                row.derivative = Some(Derivative {
                    tag: NodeTag([1; 32]),
                    slot: 0,
                    version: VersionId([2; 32]),
                })
            }
            _ => {
                let duty = BreakDuty {
                    state: "checkpoint".into(),
                    intents: vec![id],
                    anchor_seq: cell.rec().seq,
                };
                let mut b = crate::host::WriteBatch::default();
                put_rec(&mut b, table::BREAK_DUTY, epoch_key(&s, 1), &duty);
                block_on(sync.inner.db.commit(b)).unwrap();
            }
        }
        let tombstone = row
            .ops
            .iter()
            .find(|op| op.kind == "tombstone")
            .and_then(crate::store::plain_version_id)
            .map(|v| crate::store::version_idx_key(&s, &v));
        if kind == "discard" {
            assert!(
                block_on(
                    sync.inner
                        .db
                        .get(table::VERSION_IDX, tombstone.as_ref().unwrap())
                )
                .unwrap()
                .is_some()
            );
        }
        let mut receipts = Receipts::default();
        let mut b = crate::host::WriteBatch::default();
        let mut rec = cell.rec();
        block_on(receipts.expire(&sync.inner, &mut b, s, &mut rec, row)).unwrap();
        block_on(sync.inner.db.commit(b)).unwrap();
        block_on(receipts.finish(&sync.inner, s)).unwrap();
        assert!(
            block_on(sync.inner.db.scan_prefix(table::OWN_BATCH, &s.0))
                .unwrap()
                .is_empty()
        );
        if let Some(key) = tombstone {
            assert!(
                block_on(sync.inner.db.get(table::VERSION_IDX, &key))
                    .unwrap()
                    .is_none()
            );
        }
        let rows = block_on(super::intents(&sync.inner, &s)).unwrap();
        if kind == "rewrap" {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, id);
            assert!(rows[0].signed.is_none());
            assert_eq!(rows[0].state, crate::store::IntentState::Ready);
        } else {
            assert!(rows.is_empty());
        }
    }
}
