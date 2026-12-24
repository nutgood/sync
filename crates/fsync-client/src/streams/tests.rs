//! Inspect the decoded checkpoint, independent of the application's reader.
//! Public log positions, fragment counts and manifest edges may be visible.
//! The named stream, original descriptors and event data may not be.
use std::ops::Bound;

use fsync_proto::codec::Decoder;
use fsync_proto::op::{OpEnvelope, OpPlain};
use fsync_tree::journal::{Header, Stream};
use pollster::block_on;

use super::MAX_ENTRY_BYTES;
use crate::log::build::plain_meta;
use crate::objects::tests::{data, setup};
use crate::{Error, Event, PutSource};

#[test]
fn checkpoint_keeps_only_sealed_envelopes_and_private_indexes() {
    let (_server, sync, space) = setup("checkpoint-privacy@example.org");
    block_on(async {
        let name = "io.example.sql.secret_accounts";
        let text = b"DELETE FROM secret_accounts WHERE private_id = 98";
        let profile = b"employee confidential";
        let log = space.stream(name, 3).unwrap();
        let eid = log.append(text).await.unwrap();
        let big = data(77, 1_030_000);
        log.append(&big).await.unwrap();
        let reference = space
            .blobs()
            .put(
                "confidential-receipts",
                PutSource::Bytes(profile.to_vec()),
                "text/plain",
            )
            .await
            .unwrap();
        let original = reference.to_bytes();
        sync.flush().await.unwrap();
        let raw = space.log().read(0, 8).await.unwrap();
        let mut markers = Vec::new();
        for batch in &raw.entries {
            if let Ok((_, fsync_proto::op::PayloadBody::Meta(fields))) = space.log().open(batch, 0)
            {
                let m = fsync_tree::payload::decode_meta(fields.as_bytes()).unwrap();
                if let Some((h, _, payload)) = Header::from_op(&m)
                    && h.object
                {
                    markers.push(payload.to_vec());
                }
            }
        }
        assert_eq!(markers.len(), 2);
        let checkpoint = space.checkpoint_now().await.unwrap();
        let cell = space.cell().unwrap();
        let state = cell.state.lock().await;
        let tree = &state.tree.as_ref().unwrap().state;
        assert_eq!(tree.base_pos().unwrap().seq, checkpoint.seq);
        let mut rows = tree.reader().range(Bound::Unbounded, Bound::Unbounded);
        let mut count = 0;
        while let Some((key, value)) = rows.next().await.unwrap() {
            for token in [
                name.as_bytes(),
                text,
                profile,
                &eid,
                &original,
                b"confidential-receipts",
                crate::blobs::NAME.as_bytes(),
                &markers[0],
                &markers[1],
                &big[..64],
            ] {
                assert!(!key.windows(token.len()).any(|w| w == token));
                assert!(!value.windows(token.len()).any(|w| w == token));
            }
            if key[0] != 3 {
                continue;
            }
            count += 1;
            let (h, index, envelopes) = Header::decode(&value).unwrap();
            assert_eq!(h.stream.version(), 0);
            assert_eq!(h.id, [0; 16]);
            assert_eq!(index, 0);
            let mut d = Decoder::new(envelopes);
            let op: OpEnvelope = d.decode().unwrap();
            assert!(matches!(op.plain, OpPlain::Meta));
            if h.object {
                let companion: OpEnvelope = d.decode().unwrap();
                assert!(matches!(companion.plain, OpPlain::Snapshot(_)));
            }
            d.finish().unwrap();
        }
        assert_eq!(count, 3);
        assert!(
            tree.stream_page(&Stream::new(name, 3).unwrap(), 0, 1)
                .await
                .unwrap()
                .is_empty()
        );
        drop(state);
        let restored = log.reader().await.unwrap().read(0, 10).await.unwrap();
        assert!(restored[0].data == text && restored[1].data == big);
    });
}

#[test]
fn derivative_indexes_survive_a_checkpoint_and_leave_with_the_source() {
    let (server, sync, space) = setup("cache@example.org");
    block_on(async {
        let original = space
            .put("/plan", PutSource::Bytes(vec![1, 2]), Default::default())
            .await
            .unwrap();
        space.flush().await.unwrap();
        let id = original.id();
        let version = original.conflicts().await.unwrap()[0].id;
        let durable = space.stream("project", 1).unwrap();
        durable
            .reader()
            .await
            .unwrap()
            .replace_object(b"keep")
            .await
            .unwrap();
        for slot in 0..=1 {
            let log = space.derivative_stream(id, slot).unwrap();
            assert!(log.append(b"wrong channel").await.is_err());
            let reader = log.reader().await.unwrap();
            reader
                .replace_derivative(id, version, slot, &[10 + slot as u8])
                .await
                .unwrap();
        }
        space.flush().await.unwrap();
        space.checkpoint_now().await.unwrap();
        // The index is durable but a snapshot of it must not retain an
        // extra reference to optional cache bytes. The project event does.
        {
            use fsync_prolly::LeafEdges;
            let cell = space.cell().unwrap();
            let state = cell.state.lock().await;
            let tree = &state.tree.as_ref().unwrap().state;
            let mut rows = tree.reader().range(Bound::Unbounded, Bound::Unbounded);
            let mut objects = 0;
            let mut retained = Vec::new();
            while let Some((key, value)) = rows.next().await.unwrap() {
                if key[0] == 3 {
                    objects += 1;
                    fsync_tree::LeafSnapshotEdges.edges(&key, &value, &mut retained);
                }
            }
            assert_eq!((objects, retained.len()), (3, 1));
        }
        let b = crate::testing::flows::second_device(&server, &sync, "cache@example.org");
        let other = b.space("files").await.unwrap();
        for copy in [&space, &other] {
            for slot in 0..=1 {
                let log = copy.derivative_stream(id, slot).unwrap();
                let latest = log
                    .reader()
                    .await
                    .unwrap()
                    .latest(16)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(latest.data, vec![10 + slot as u8]);
            }
        }
        original.delete().await.unwrap();
        let plan = space.plan_trash(&[id]).await.unwrap();
        space.discard_trash(plan).await.unwrap();
        space.checkpoint_now().await.unwrap();
        b.flush().await.unwrap();
        for copy in [&space, &other] {
            for slot in 0..=1 {
                let preview = copy
                    .derivative_stream(id, slot)
                    .unwrap()
                    .reader()
                    .await
                    .unwrap();
                assert!(preview.latest(16).await.unwrap().is_none());
                assert!(
                    preview
                        .replace_derivative(id, version, slot, b"late")
                        .await
                        .is_err()
                );
            }
            let kept = copy
                .stream("project", 1)
                .unwrap()
                .reader()
                .await
                .unwrap()
                .latest(16)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(kept.data, b"keep");
        }
    });
}

#[test]
fn rejected_preview_never_blocks_the_next_user_write() {
    use fsync_proto::ErrorCode;
    for refusal in [
        ErrorCode::HeadConflict,
        ErrorCode::KeyNotHeld,
        ErrorCode::Other("unsupported_preview".into()),
    ] {
        let (server, _sync, space) = setup("cache@example.org");
        block_on(async {
            let source = space
                .put("/source", PutSource::Bytes(vec![1]), Default::default())
                .await
                .unwrap();
            space.flush().await.unwrap();
            let version = source.conflicts().await.unwrap()[0].id;
            let cache = space.derivative_stream(source.id(), 0).unwrap();
            let seen = std::rc::Rc::new(std::cell::Cell::new(false));
            let only = seen.clone();
            server.set_intercept(move |req| {
                if req.url.contains("/derived/") {
                    only.set(true);
                    Some(crate::testing::flows::problem_resp(refusal.clone()))
                } else {
                    None
                }
            });
            cache
                .reader()
                .await
                .unwrap()
                .replace_derivative(source.id(), version, 0, b"discardable")
                .await
                .unwrap();
            let keep = space.mkdir("/user").await.unwrap();
            space.flush().await.unwrap();
            assert!(seen.get());
            assert!(space.pending().await.unwrap().is_empty());
            assert!(
                cache
                    .reader()
                    .await
                    .unwrap()
                    .latest(32)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(space.node("/user").await.unwrap().unwrap().id(), keep.id());
        });
    }
}

#[test]
fn forged_private_slots_and_missing_companions_cannot_be_committed() {
    let (_server, sync, space) = setup("checkpoint-malformed@example.org");
    block_on(async {
        let mut events = sync.events();
        for case in 0..3 {
            space
                .staged(
                    "invalid application marker".into(),
                    async move |_, _, stage| {
                        let h = Header {
                            stream: if case == 0 {
                                Stream::sealed(&[0; 32])
                            } else {
                                Stream::new("notes", 1).unwrap()
                            },
                            account: stage.account,
                            device: if case == 1 {
                                Default::default()
                            } else {
                                stage.device
                            },
                            id: [1; 16],
                            parts: 1,
                            through: 0,
                            object: case == 2,
                            guard: None,
                        };
                        stage.push(plain_meta(&h.op(0, b"invalid marker"))).await?;
                        Ok(())
                    },
                )
                .await
                .unwrap();
            sync.flush().await.unwrap();
        }
        let faulty = std::iter::from_fn(|| events.try_next())
            .filter(|e| matches!(e, Event::FaultyOp { .. }))
            .count();
        assert_eq!(faulty, 3);
        let reader = space.stream("notes", 1).unwrap().reader().await.unwrap();
        assert!(reader.read(0, 1).await.unwrap().is_empty());
        assert!(
            reader
                .tree
                .state
                .stream_page(&Stream::sealed(&[0; 32]), 0, 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            reader.guarded().append(&vec![0; MAX_ENTRY_BYTES + 1]).await,
            Err(Error::TxTooLarge)
        ));
    })
}

#[test]
fn separate_history_breaks_can_share_an_anchor_without_sharing_a_guard() {
    use crate::Delivery;
    use crate::invites::tests::{invitee, opts};
    use crate::keyring::keys::Deriver;
    let (server, owner, space) = setup("period-owner@example.org");
    let key = "private.only.history";
    let log = space.stream(key, 2).unwrap();
    let body = b"private original application schema";
    block_on(log.append(body)).unwrap();
    block_on(owner.flush()).unwrap();
    let anchor = block_on(log.reader()).unwrap().verified();
    let join = |email: &str| {
        let guest = invitee(&server, email, false);
        let invite =
            block_on(space.share("/", opts(email, false, Delivery::SelfDelivered))).unwrap();
        block_on(guest.accept_invite(&invite.link, None)).unwrap();
        block_on(crate::invites::complete_pending(&owner.inner)).unwrap();
        block_on(owner.flush()).unwrap();
        block_on(owner.flush()).unwrap();
        block_on(guest.flush()).unwrap();
        guest
    };
    let first = join("period-first@example.org");
    let reader = block_on(log.reader()).unwrap();
    assert_eq!(reader.history_floor(), anchor);
    assert_eq!(reader.verified(), anchor);
    assert_eq!(reader.history_generation(), 1);
    let second = join("period-second@example.org");
    block_on(async {
        let current = log.reader().await.unwrap();
        assert_eq!(current.history_floor(), anchor);
        assert_eq!(current.history_generation(), 2);
        assert_eq!(reader.generation_at(anchor), Some(0));
        assert_eq!(current.generation_at(anchor), Some(0));
        assert!(
            matches!(reader.guarded().append(body).await, Err(Error::InvalidArgument(m)) if m == "history_changed")
        );
        current.guarded().append(b"new baseline").await.unwrap();
        owner.flush().await.unwrap();
        space.checkpoint_now().await.unwrap();
        for user in [first, second] {
            user.flush().await.unwrap();
            assert!(
                Deriver::new(&user.inner)
                    .epoch_keys(&space.id(), 0)
                    .is_none()
            );
            let shared = user.space_by_id(space.id()).await.unwrap();
            let r = shared.stream(key, 2).unwrap().reader().await.unwrap();
            assert_eq!(r.history_generation(), 2);
            assert_eq!(r.generation_at(anchor), None);
            assert_eq!(r.generation_at(anchor + 1), Some(2));
            let events = r.read(0, 10).await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, b"new baseline");

            // Inspect the complete decrypted checkpoint on the new member's
            // device, bypassing stream APIs and their history filtering.
            let mut pages = r
                .tree
                .state
                .reader()
                .range(Bound::Unbounded, Bound::Unbounded);
            let mut records = 0;
            while let Some((k, v)) = pages.next().await.unwrap() {
                if k[0] == 3 {
                    records += 1;
                }
                for token in [key.as_bytes(), body] {
                    assert!(!k.windows(token.len()).any(|w| w == token));
                    assert!(!v.windows(token.len()).any(|w| w == token));
                }
            }
            assert_eq!(records, 2);
        }
    });
}

#[test]
fn an_unpublished_signed_event_cannot_be_resigned_after_a_grant() {
    use crate::invites::tests::{invitee, opts};
    use crate::testing::flows::second_device;
    use crate::{Delivery, outbox};
    let email = "guarded-retry@example.org";
    let (server, owner, space) = setup(email);
    let admin = second_device(&server, &owner, email);
    let name = "private.retry";
    let payload = b"transaction using earlier schema";
    let log = space.stream(name, 1).unwrap();
    let guarded = block_on(log.reader()).unwrap().guarded();
    let id = block_on(guarded.append(payload)).unwrap();
    let intent = block_on(space.pending()).unwrap()[0].intent;
    let cell = space.cell().unwrap();
    block_on(outbox::sign_intent(&owner.inner, &cell, intent)).unwrap();
    assert_eq!(block_on(space.pending()).unwrap()[0].state, "sent");
    let attachment = block_on(space.blobs().put(
        "attachment",
        PutSource::Bytes(b"public attachment".to_vec()),
        "text/plain",
    ))
    .unwrap();

    // Only the second device contacts the server while membership changes.
    let guest = invitee(&server, "guarded-retry-guest@example.org", false);
    let shared = block_on(admin.space_by_id(space.id())).unwrap();
    let invite = block_on(shared.share(
        "/",
        opts(
            "guarded-retry-guest@example.org",
            false,
            Delivery::SelfDelivered,
        ),
    ))
    .unwrap();
    block_on(guest.accept_invite(&invite.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&admin.inner)).unwrap();
    block_on(admin.flush()).unwrap();
    block_on(admin.flush()).unwrap();

    block_on(async {
        owner.flush().await.unwrap();
        let blocked = space.pending().await.unwrap();
        assert_eq!(blocked.len(), 1);
        assert_eq!(
            blocked[0].blocked.as_ref().unwrap().as_str(),
            "history_changed"
        );
        let withheld = log.reader().await.unwrap();
        assert_eq!(withheld.blocked().len(), 1);
        assert_eq!(withheld.blocked()[0].intent, intent);
        assert_eq!(
            withheld
                .blocked_entry(&withheld.blocked()[0])
                .await
                .unwrap()
                .data,
            payload
        );
        assert!(
            space
                .stream(name, 2)
                .unwrap()
                .reader()
                .await
                .unwrap()
                .blocked()
                .is_empty()
        );
        let saved = log.pending_entry(intent).await.unwrap();
        assert!(saved.id == id && saved.data == payload);
        let page = space.log().read(0, 64).await.unwrap();
        let record = page.entries.last().unwrap();
        let snapshot = &record.batch.ops[1];
        let keys = crate::keyring::keys::Deriver::new(&owner.inner)
            .epoch_keys(&space.id(), snapshot.epoch)
            .unwrap();
        // Exercise the historical wire form too: the descriptor from
        // staging can predate the authoritative signed snapshot wrap.
        let active = crate::blobs::BlobRef::signed(
            space.id(),
            &keys,
            &attachment.to_bytes(),
            snapshot,
            record.batch.seen_seq,
        )
        .unwrap();
        assert_eq!(active.id(), attachment.id());
        assert_ne!(active, attachment);
        let reader = log.reader().await.unwrap();
        assert!(reader.read(0, 1).await.unwrap().is_empty());
        reader.guarded().append(b"fresh").await.unwrap();
        owner.flush().await.unwrap();
        guest.flush().await.unwrap();
        let remote = guest
            .space_by_id(space.id())
            .await
            .unwrap()
            .stream(name, 1)
            .unwrap();
        let visible = remote.reader().await.unwrap().read(0, 10).await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].data, b"fresh");
        assert_eq!(
            remote
                .space()
                .blobs()
                .get(&active, None)
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            b"public attachment"
        );
    });
}
