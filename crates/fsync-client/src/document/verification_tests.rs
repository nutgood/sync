//! Signed op verification and truncation-safe document checkpoints, independent
//! of the higher-level editing API.
use fsync_document::{Edit, Replica};
use fsync_proto::codec::Bytes;
use fsync_proto::op::{OpPlain, PayloadBody};
use fsync_tree::{ROOT, TreeOp, kind};
use pollster::block_on;

use super::snapshot;
use crate::objects::{plain_op, tests::setup};
use crate::testing::flows::second_device;
use crate::{DeviceId, Error, Event, NodeId, Space, WriteBatch, store::table};

const USER: &str = "doc@example.org";
const NODE: NodeId = NodeId([42; 16]);

fn update(doc: &Replica, author: DeviceId, text: &str) -> fsync_document::Change {
    doc.edit(
        author,
        None,
        None,
        &[Edit::Splice {
            at: 0,
            delete: 0,
            insert: text.into(),
        }],
    )
    .unwrap()
    .unwrap()
}

async fn stage(s: &Space, create: bool, changes: Vec<Vec<u8>>) {
    s.staged("test document".into(), async move |_, _, st| {
        if create {
            st.tree(TreeOp::Create {
                node: NODE,
                parent: ROOT,
                name: "notes".into(),
                kind: kind::DOCUMENT,
            })
            .await?;
        }
        for bytes in changes {
            st.push(plain_op(
                &OpPlain::Doc,
                &PayloadBody::Doc(Bytes(bytes)),
                Some(NODE),
            ))
            .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

async fn load(s: &Space) -> Result<Replica, Error> {
    let cell = s.cell()?;
    let mut st = cell.state.lock().await;
    crate::log::ensure_tree(&s.inner, &cell, &mut st).await?;
    snapshot::load(&s.inner, &cell, &st.tree.as_ref().unwrap().state, NODE).await
}

#[test]
fn invalid_signed_edit_is_a_noop_without_losing_the_rest_of_the_batch() {
    let (_srv, sync, space) = setup(USER);
    block_on(async {
        let mut events = sync.events();
        let author = sync.inner.ready_identity().unwrap().device_id();
        let a = update(&Replica::default(), author, "one");
        let b = update(&a.replica, author, "two ");
        let duplicate = a.update.clone();
        stage(
            &space,
            true,
            vec![a.update, vec![0x80, 0x77], b.update, duplicate],
        )
        .await;
        sync.flush().await.unwrap();
        let doc = load(&space).await.unwrap();
        assert_eq!(doc.content().text(), "two one");
        assert_eq!(doc.state_hash(), b.replica.state_hash());
        let bad: Vec<_> = std::iter::from_fn(|| events.try_next())
            .filter_map(|e| match e {
                Event::FaultyOp { index, .. } => Some(index),
                _ => None,
            })
            .collect();
        assert_eq!(bad, vec![2, 4]);
        let row = space.directory().await.unwrap().entry(NODE).await.unwrap();
        assert_eq!(row.kind, crate::NodeKind::Document);
        let cell = space.cell().unwrap();
        let st = cell.state.lock().await;
        let rec = st
            .tree
            .as_ref()
            .unwrap()
            .state
            .record(NODE)
            .await
            .unwrap()
            .unwrap()
            .doc
            .unwrap();
        assert_eq!(rec.n, 2);
        assert_eq!(rec.last.idx, 3);
        assert_eq!(rec.state, b.replica.state_hash());
    });
}

#[test]
fn immediate_checkpoint_snapshots_pending_edits_and_replays_historical_state() {
    let (srv, sync, space) = setup(USER);
    block_on(async {
        let author = sync.inner.ready_identity().unwrap().device_id();
        let one = update(&Replica::default(), author, "first");
        stage(&space, true, vec![one.update]).await;
        let cp = space.checkpoint_now().await.unwrap();
        assert_eq!(space.cell().unwrap().rec().tree_base.unwrap().seq, cp.seq);
        assert_eq!(sync.status().pending_batches, 0);
        assert_eq!(load(&space).await.unwrap().content().text(), "first");
        let second = second_device(&srv, &sync, USER);
        let peer = second.space_by_id(space.id()).await.unwrap();
        assert_eq!(
            load(&peer).await.unwrap().state_hash(),
            one.replica.state_hash()
        );
        // Simulate the first read of a cold checkpoint. No local replica
        // row exists, so the snapshot and its current tree digest must agree.
        let mut clear = WriteBatch::default();
        clear.delete(table::DOCUMENT, [&space.id().0[..], &NODE.0].concat());
        second.inner.db.commit(clear).await.unwrap();
        let pin = peer.pin("/notes", true).await.unwrap().unwrap();
        assert_eq!(pin.documents, 1);
        assert_eq!(pin.bytes, one.replica.snapshot().len() as u64);
        assert_eq!(pin.state, crate::PinState::Ready);
        let first_size = second.pin_usage().0;
        let root = peer.pin("/", true).await.unwrap().unwrap();
        assert_eq!(root.documents, 1);
        assert_eq!(root.skipped, 0);
        assert_eq!(second.pin_usage().0, first_size);
        peer.pin("/", false).await.unwrap();
        srv.set_intercept(|r| panic!("a pinned read used the network: {}", r.url));
        assert_eq!(load(&peer).await.unwrap().content().text(), "first");
        srv.set_intercept(|_| None);
        let two = update(&one.replica, author, "next ");
        stage(&space, false, vec![two.update]).await;
        let cp2 = space.checkpoint_now().await.unwrap();
        assert!(cp2.seq > cp.seq);
        second.flush().await.unwrap();
        let rec = peer.cell().unwrap().rec();
        assert!(rec.objections.is_empty());
        assert_eq!(rec.tree_base.unwrap().seq, cp2.seq);
        let pin = second.pins().unwrap()[0];
        assert_eq!(pin.state, crate::PinState::Ready);
        assert_eq!(pin.bytes, two.replica.snapshot().len() as u64);
        assert_eq!(
            load(&peer).await.unwrap().state_hash(),
            two.replica.state_hash()
        );
        assert_eq!(load(&peer).await.unwrap().content().text(), "next first");
    });
}

#[test]
fn a_replay_error_does_not_postpone_a_recovered_signer_in_another_space() {
    let (srv, sync, space) = setup(USER);
    block_on(async {
        let doc = source(&space).await;
        let uploads = sync.create_space("uploads").await.unwrap();
        sync.flush().await.unwrap();
        let other = second_device(&srv, &sync, USER);
        let ready = other.space_by_id(uploads.id()).await.unwrap();
        other.flush().await.unwrap();
        ready.mkdir("/retry").await.unwrap();
        let id = ready.pending().await.unwrap()[0].intent;
        other
            .inner
            .signing_wait(&ready.cell().unwrap(), id, Some(&Error::DocumentMemory));
        doc.edit(&[Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Remote ".into(),
        }])
        .await
        .unwrap();
        sync.flush().await.unwrap();
        {
            let _panic = fsync_document::test_engine_panic();
            assert!(matches!(other.flush().await, Err(Error::DocumentEngine)));
        }
        assert!(other.status().document_errors.contains(&space.id()));
        assert!(ready.pending().await.unwrap().is_empty());
        assert!(other.status().waiting_for_memory.is_empty());
        sync.flush().await.unwrap();
        assert!(uploads.node("/retry").await.unwrap().is_some());
        other.flush().await.unwrap();
        assert!(other.status().document_errors.is_empty());
    });
}

#[test]
fn a_document_stop_during_signing_survives_an_unrelated_pull() {
    for discard in [false, true] {
        let (srv, sync, space) = setup(USER);
        block_on(async {
            let doc = source(&space).await;
            sync.flush().await.unwrap();
            let other = second_device(&srv, &sync, USER);
            let peer = other.space_by_id(space.id()).await.unwrap();
            let cell = peer.cell().unwrap();
            let edit = |text: &str| Edit::Splice {
                at: 0,
                delete: 0,
                insert: text.into(),
            };
            peer.doc("/source")
                .await
                .unwrap()
                .edit(&[edit("My ")])
                .await
                .unwrap();
            let draft = peer.pending().await.unwrap()[0].intent;
            let base = cell.rec().seq;
            doc.edit(&[edit("New ")]).await.unwrap();
            sync.flush().await.unwrap();
            let cp = space.checkpoint_now().await.unwrap();
            srv.truncate(&space.id(), cp.seq + 1);
            crate::sync_loop::catch_up(&other.inner, &cell)
                .await
                .unwrap();
            assert!(cell.rec().base_seq > base);
            if discard {
                let _tiny = fsync_document::test_memory_budget(64);
                let stopped = crate::outbox::sign_intent(&other.inner, &cell, draft).await;
                assert!(matches!(stopped, Err(Error::DocumentMemory)), "{stopped:?}");
            } else {
                let _panic = fsync_document::test_engine_panic();
                let stopped = crate::outbox::sign_intent(&other.inner, &cell, draft).await;
                assert!(matches!(stopped, Err(Error::DocumentEngine)), "{stopped:?}");
            }
            crate::sync_loop::catch_up(&other.inner, &cell)
                .await
                .unwrap();
            let status = other.status();
            assert_eq!(status.waiting_for_memory.contains(&space.id()), discard);
            assert_eq!(status.document_errors.contains(&space.id()), !discard);
            assert!(status.faulted.is_empty());
            if discard {
                other
                    .discard_pending_write(space.id(), draft)
                    .await
                    .unwrap();
            } else {
                other.flush().await.unwrap();
                sync.flush().await.unwrap();
                assert!(doc.read().await.unwrap().text().contains("My "));
            }
            assert!(peer.pending().await.unwrap().is_empty());
            assert!(other.status().waiting_for_memory.is_empty());
            assert!(other.status().document_errors.is_empty());
        });
    }
}

#[test]
fn checkpoint_settles_multiple_batches_of_verified_documents() {
    let (_srv, sync, space) = setup(USER);
    block_on(async {
        let author = sync.inner.ready_identity().unwrap().device_id();
        space
            .staged("many documents".into(), async move |_, _, st| {
                for i in 1..=17_u8 {
                    let node = NodeId([i; 16]);
                    st.tree(TreeOp::Create {
                        node,
                        parent: ROOT,
                        name: format!("note {i}"),
                        kind: kind::DOCUMENT,
                    })
                    .await?;
                    let change = update(&Replica::default(), author, &format!("line {i}"));
                    st.push(plain_op(
                        &OpPlain::Doc,
                        &PayloadBody::Doc(Bytes(change.update)),
                        Some(node),
                    ))
                    .await?;
                }
                Ok(())
            })
            .await
            .unwrap();
        let cp = space.checkpoint_now().await.unwrap();
        assert!(space.pending().await.unwrap().is_empty());
        let cell = space.cell().unwrap();
        let st = cell.state.lock().await;
        let state = &st.tree.as_ref().unwrap().state;
        assert!(state.unsafe_documents().await.unwrap().is_empty());
        let mut batches = std::collections::BTreeSet::new();
        for i in 1..=17_u8 {
            let node = NodeId([i; 16]);
            let rec = state.record(node).await.unwrap().unwrap();
            let snap = rec.doc.unwrap().snapshot.unwrap();
            assert!(snap.pos.seq <= cp.seq);
            batches.insert(snap.pos.seq);
            let doc = snapshot::load(&space.inner, &cell, state, node)
                .await
                .unwrap();
            assert_eq!(doc.content().text(), format!("line {i}"));
        }
        assert!(batches.len() >= 2);
    });
}

#[test]
fn a_mismatched_snapshot_never_makes_a_document_safe_to_truncate() {
    use crate::store::{JobChunk, UploadJob};
    use fsync_crypto::wrap::SYM_WRAP_LEN;
    use fsync_proto::ids::Hash32;
    use fsync_proto::op::{SnapshotBody, SnapshotPlain};

    let (_srv, sync, space) = setup(USER);
    block_on(async {
        let author = sync.inner.ready_identity().unwrap().device_id();
        let doc = update(&Replica::default(), author, "retained");
        stage(&space, true, vec![doc.update]).await;
        sync.flush().await.unwrap();
        let mut events = sync.events();
        let expected = doc.replica.state_hash();
        space
            .staged(
                "invalid snapshot".into(),
                async move |inner, cell, stage| {
                    // This is a well-formed upload and a valid signature but its
                    // encrypted image does not describe the stated document.
                    let other = snapshot::seal(cell, &Replica::default())?;
                    let id = other.manifest_id;
                    let edges = fsync_chunk::edges_hash(&[]);
                    let mut op = plain_op(
                        &OpPlain::Snapshot(SnapshotPlain {
                            manifest_id: id,
                            edges_hash: edges,
                        }),
                        &PayloadBody::Snapshot(SnapshotBody {
                            seq: cell.rec().seq,
                            state: Hash32(expected),
                            node_id: NODE,
                            fk_wrap: [0; SYM_WRAP_LEN],
                        }),
                        Some(NODE),
                    );
                    op.fk = Some(*other.key.expose_secret());
                    stage.push(op).await?;
                    inner
                        .db
                        .blob_put(crate::BlobKind::Pending, &id.0, &other.object)
                        .await?;
                    stage.pending_bytes = other.object.len() as u64;
                    stage.uploads.push(UploadJob {
                        edges: vec![],
                        chunks: vec![JobChunk(crate::ChunkId(id.0), stage.pending_bytes)],
                        locality: [0; 32],
                        uploaded: 0,
                        edges_done: false,
                        edges_hash: edges,
                        manifest_id: id,
                    });
                    Ok(())
                },
            )
            .await
            .unwrap();
        sync.flush().await.unwrap();
        assert!(
            std::iter::from_fn(|| events.try_next()).any(|e| matches!(e, Event::FaultyOp { .. }))
        );
        let cell = space.cell().unwrap();
        {
            let st = cell.state.lock().await;
            assert_eq!(
                st.tree
                    .as_ref()
                    .unwrap()
                    .state
                    .unsafe_documents()
                    .await
                    .unwrap(),
                vec![NODE]
            );
        }
        assert_eq!(load(&space).await.unwrap().state_hash(), expected);
        let before = cell.rec().seq;
        let valid = space.checkpoint_now().await.unwrap();
        assert_eq!(valid.seq, before + 1);
        assert_eq!(cell.rec().tree_base.unwrap().seq, valid.seq);
        assert_eq!(load(&space).await.unwrap().content().text(), "retained");
    });
}

/// Give someone access to the current content only, which starts a new
/// history for every document in the space.
pub(crate) fn grant_without_history(
    srv: &crate::testing::fake::FakeServer,
    admin: &crate::Sync,
    s: &Space,
) {
    use crate::invites::tests::{invitee, opts};
    let inv = block_on(s.share(
        "/",
        opts("reader@example.org", false, crate::Delivery::SelfDelivered),
    ))
    .unwrap();
    let guest = invitee(srv, "reader@example.org", false);
    block_on(guest.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&admin.inner)).unwrap();
    assert!(snapshot::last_break_epoch(&s.cell().unwrap()).is_some());
}

async fn source(space: &Space) -> super::Document {
    let doc = space.doc("/source").await.unwrap();
    doc.edit(&[
        Edit::Splice {
            at: 0,
            delete: 0,
            insert: "Packing list".into(),
        },
        Edit::Format {
            start: 0,
            end: 7,
            style: fsync_document::Style::Bold,
            enabled: true,
        },
        Edit::InsertItem {
            at: 0,
            value: "tent".into(),
        },
    ])
    .await
    .unwrap();
    doc
}

async fn copy(space: &Space, doc: &super::Document, name: &str) -> super::Document {
    let (revision, _) = doc.read_revision().await.unwrap();
    let root = space.node("/").await.unwrap().unwrap();
    let kind = space.confidentiality().unwrap();
    doc.copy_to(revision, &root, name, kind).await.unwrap()
}

fn same(a: &super::Content, b: &super::Content) {
    assert_eq!(
        (&a.runs, &a.fields, &a.items),
        (&b.runs, &b.fields, &b.items)
    );
}

#[test]
fn queued_copy_after_a_history_break_keeps_its_content_and_named_versions() {
    // A new period can already have a batch, or start with the copy itself.
    for settled in [true, false] {
        let (srv, sync, space) = setup(USER);
        let doc = block_on(source(&space));
        block_on(sync.flush()).unwrap();
        grant_without_history(&srv, &sync, &space);
        block_on(async {
            if settled {
                sync.flush().await.unwrap();
            }
            let expected = doc.read().await.unwrap();
            let copied = copy(&space, &doc, "copy").await;
            assert!(!space.pending().await.unwrap().is_empty());
            same(&copied.read().await.unwrap(), &expected);
            copied.tag("v1").await.unwrap();
            same(&copied.at_tag("v1").await.unwrap(), &expected);
            // Positions refer to the copied text, not to an empty document.
            copied
                .edit(&[Edit::Splice {
                    at: 12,
                    delete: 0,
                    insert: " 2027".into(),
                }])
                .await
                .unwrap();
            assert_eq!(copied.read().await.unwrap().text(), "Packing list 2027");
            sync.flush().await.unwrap();
            assert!(space.pending().await.unwrap().is_empty());
            assert_eq!(copied.read().await.unwrap().text(), "Packing list 2027");
            same(&copied.at_tag("v1").await.unwrap(), &expected);
        });
        let other = second_device(&srv, &sync, USER);
        block_on(async {
            let peer = other.space_by_id(space.id()).await.unwrap();
            let remote = peer.doc("/copy").await.unwrap();
            assert_eq!(remote.read().await.unwrap().text(), "Packing list 2027");
            same(
                &remote.at_tag("v1").await.unwrap(),
                &doc.read().await.unwrap(),
            );
        });
    }
}

#[test]
fn copy_queued_before_a_history_break_stays_readable_but_an_older_edit_does_not() {
    let (srv, sync, space) = setup(USER);
    let doc = block_on(source(&space));
    block_on(space.doc("/plain")).unwrap();
    block_on(sync.flush()).unwrap();
    let other = second_device(&srv, &sync, USER);
    let away = block_on(other.space_by_id(space.id())).unwrap();
    // This device has not heard of the grant and has not sent anything.
    let (copied, plain) = block_on(async {
        let from = away.doc("/source").await.unwrap();
        let copied = copy(&away, &from, "copy").await;
        let plain = away.doc("/plain").await.unwrap();
        plain
            .edit(&[Edit::Splice {
                at: 0,
                delete: 0,
                insert: "old draft".into(),
            }])
            .await
            .unwrap();
        (copied, plain)
    });
    grant_without_history(&srv, &sync, &space);
    block_on(sync.flush()).unwrap();
    block_on(async {
        let expected = doc.read().await.unwrap();
        let cell = away.cell().unwrap();
        crate::keyring::fetch_keyring(&other.inner, &cell)
            .await
            .unwrap();
        crate::sync_loop::catch_up(&other.inner, &cell)
            .await
            .unwrap();
        assert!(snapshot::last_break_epoch(&cell).is_some());
        assert_eq!(away.pending().await.unwrap().len(), 2);
        same(&copied.read().await.unwrap(), &expected);
        assert_eq!(plain.read().await.unwrap().text(), "");
        copied.tag("v1").await.unwrap();
        other.flush().await.unwrap();
        sync.flush().await.unwrap();
        let delivered = space.doc("/copy").await.unwrap();
        same(&delivered.read().await.unwrap(), &expected);
        same(&delivered.at_tag("v1").await.unwrap(), &expected);
        // The edit to an existing document predates the grant. It is held for
        // recovery and never becomes part of the new history.
        let held = away.pending().await.unwrap();
        assert_eq!(held.len(), 1);
        let draft = other
            .pending_document(space.id(), held[0].intent)
            .await
            .unwrap();
        assert_eq!(draft.text(), "old draft");
        assert_eq!(
            space
                .doc("/plain")
                .await
                .unwrap()
                .read()
                .await
                .unwrap()
                .text(),
            ""
        );
    });
}

#[test]
fn only_failures_shared_by_every_device_decide_the_outcome_of_an_update() {
    use fsync_document::Error as E;
    assert_eq!(super::verdict(Ok(7)).unwrap(), Some(7));
    for shared in [E::Invalid, E::Peer, E::History, E::Limit, E::Edit] {
        assert_eq!(super::verdict::<()>(Err(shared)).unwrap(), None);
    }
    assert!(matches!(
        super::verdict::<()>(Err(E::Memory)),
        Err(Error::DocumentMemory)
    ));
    assert!(matches!(
        super::verdict::<()>(Err(E::Engine)),
        Err(Error::DocumentEngine)
    ));
    assert!(matches!(super::verdict::<()>(Err(E::Rng)), Err(Error::Rng)));
}
