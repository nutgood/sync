//! The low-level API uses the same real outbox and verification path as files.
use std::time::Duration;

use fsync_client::{
    Delivery, Error, KeyChoice, PutSource, Role, Space, blobs::BlobRef, streams::Entry,
};
use fsync_e2e::{DeviceOpts, Matcher, TestEnv, calls, eventually, run_local};
use fsync_proto::op::PayloadBody;

use crate::sharing::opts;
use crate::util::{capture, data};

fn add(n: &mut u64, event: &Entry) -> Result<(), Error> {
    if event.through > 0 {
        *n = 0;
    }
    *n += u64::from_be_bytes(event.data[..8].try_into().unwrap());
    Ok(())
}

#[test]
fn transactions_resume_after_offline_restart_and_replay_after_compaction() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("streams@example.org"),
                "One",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("streams").await.unwrap();
        d.flush().await;
        let id = s.id();
        let label = "net.example.collab.likes.private";
        let reducer = s.register_type(label, 1, add).unwrap();
        let before = s.log().read(0, 16).await.unwrap().through;
        d.net.set_offline(true);
        let mut payload = 42_u64.to_be_bytes().to_vec();
        payload.extend(vec![44; 37327]);
        payload.extend_from_slice(b"private multi-part event");
        let event_id = reducer.append(&payload).await.unwrap();
        assert_eq!(reducer.state().await.unwrap(), 42);
        assert!(s.list("/").await.unwrap().is_empty());
        assert_eq!(s.log().read(0, 16).await.unwrap().through, before);
        assert!(
            s.stream(label, 2)
                .unwrap()
                .reader()
                .await
                .unwrap()
                .read(0, 1)
                .await
                .unwrap()
                .is_empty()
        );
        let pending = reducer
            .stream()
            .reader()
            .await
            .unwrap()
            .read(0, 1)
            .await
            .unwrap();
        assert_eq!(pending[0].id, event_id);
        assert!(pending[0].pending);
        assert!(reducer.stream().compact(before + 1, &[]).await.is_err());
        drop((reducer, s));
        let d = d.restart(&env).await;
        let s = d.sync.space_by_id(id).await.unwrap();
        let a = s.register_type(label, 1, add).unwrap();
        let old = a.stream().reader().await.unwrap();
        assert_eq!(old.read(0, 1).await.unwrap(), pending);
        let cap = capture(&d.net, Matcher::call(calls::LOG_APPEND));
        d.net.set_offline(false);
        d.flush().await;
        assert_eq!(cap.borrow().len(), 1);
        for secret in [label, "private multi-part event"] {
            assert!(
                !cap.borrow()[0]
                    .body
                    .windows(secret.len())
                    .any(|x| x == secret.as_bytes())
            );
        }
        let raw = s.log().read(before, 1).await.unwrap();
        assert_eq!((raw.next, raw.through), (before + 1, before + 1));
        assert_eq!(raw.entries[0].batch.ops.len(), 3);
        assert!(matches!(
            s.log().open(&raw.entries[0], 1).unwrap().1,
            PayloadBody::Meta(_)
        ));
        assert_eq!(old.read(0, 1).await.unwrap(), pending, "frozen read");
        let fresh = a.stream().reader().await.unwrap().read(0, 1).await.unwrap();
        assert_eq!(fresh[0].data, payload);
        assert!(!fresh[0].pending);
        assert_eq!(fresh[0].id, event_id);
        assert_eq!(fresh[0].device, raw.entries[0].batch.device_id);

        let e = env
            .second_device(&d, "Two", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let remote = e.sync.space_by_id(id).await.unwrap();
        let b = remote.register_type(label, 1, add).unwrap();
        e.flush().await;
        assert_eq!(b.state().await.unwrap(), 42);
        d.net.set_offline(true);
        a.stream()
            .compact(raw.through, &42_u64.to_be_bytes())
            .await
            .unwrap();
        s.log()
            .append(label, 1, &7_u64.to_be_bytes())
            .await
            .unwrap();
        assert_eq!(a.state().await.unwrap(), 49);
        b.append(&9_u64.to_be_bytes()).await.unwrap();
        e.flush().await;
        d.net.set_offline(false);
        d.flush().await;
        e.flush().await;
        assert_eq!(a.state().await.unwrap(), 58);
        assert_eq!(b.state().await.unwrap(), 58);
        let entries = a
            .stream()
            .reader()
            .await
            .unwrap()
            .read(0, 10)
            .await
            .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].device, b.stream().device_id().unwrap());
        assert_eq!(entries[1].through, raw.through);
        assert_eq!(entries[2].device, a.stream().device_id().unwrap());
    });
}

#[test]
fn app_data_and_encrypted_blobs_survive_an_expired_log() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("blobs@example.org"),
                "Writer",
                DeviceOpts::default(),
            )
            .await;
        let s = d.sync.space("app store").await.unwrap();
        d.flush().await;
        let chunks = capture(&d.net, Matcher::call(calls::CHUNKS_PUT));
        let batches = capture(&d.net, Matcher::call(calls::LOG_APPEND));
        d.net.set_offline(true);
        let blobs = s.blobs();
        let name = "private-inventory-2026";
        let sample = b"this must stay entirely private";
        let mut bytes = data("random bytes", 5_764_213);
        bytes[..sample.len()].copy_from_slice(sample);
        let transfer = d.sync.transfer();
        let r = transfer
            .run(blobs.put(
                name,
                PutSource::Bytes(bytes.clone()),
                "application/octet-stream",
            ))
            .await
            .unwrap();
        assert_eq!(transfer.progress().prepared_bytes, bytes.len() as u64);
        assert_eq!(
            transfer.progress().phase,
            fsync_client::TransferPhase::Pending
        );
        let small = blobs
            .put("small", PutSource::Bytes(sample.to_vec()), "text/plain")
            .await
            .unwrap();
        let saved = r.to_bytes();
        assert_eq!(BlobRef::from_bytes(&saved).unwrap(), r);
        assert_eq!(blobs.list().await.unwrap(), [r.clone(), small.clone()]);
        assert_eq!(
            blobs
                .get(&r, Some((77, 155)))
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            bytes[77..155]
        );
        assert_eq!(
            blobs
                .get(&small, Some((7, 9000)))
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            sample[7..]
        );
        assert_eq!(s.pending().await.unwrap().len(), 2);
        s.log().append("my test", 1, &saved).await.unwrap();
        d.net.set_offline(false);
        d.flush().await;
        assert!(matches!(
            transfer.progress().phase,
            fsync_client::TransferPhase::Synced(_)
        ));
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(blobs.list().await.unwrap().len(), 2);
        for req in chunks.borrow().iter().chain(batches.borrow().iter()) {
            for token in [name.as_bytes(), sample, &saved] {
                assert!(!req.body.windows(token.len()).any(|w| w == token))
            }
        }
        let snap = s.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        d.flush().await;
        let e = env
            .second_device(&d, "Cold", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let remote = e.sync.space_by_id(s.id()).await.unwrap();
        e.flush().await;
        assert!(e.net.count(calls::CHECKPOINTS) > 0);
        let page = remote.log().read(0, 8).await.unwrap();
        assert_eq!(page.base, snap.seq);
        assert_eq!(page.next, page.through);
        assert!(remote.list("/").await.unwrap().is_empty());
        let events = remote
            .stream("my test", 1)
            .unwrap()
            .reader()
            .await
            .unwrap()
            .read(0, 1)
            .await
            .unwrap();
        assert_eq!(events[0].data, saved);
        let blobs = remote.blobs();
        assert_eq!(blobs.list().await.unwrap(), [r.clone(), small.clone()]);
        let stream = blobs.get(&r, None).await.unwrap();
        let mut sink = fsync_client_native::Writer(Vec::new());
        let transfer = e.sync.transfer();
        let received = transfer.run(stream.read_to(&mut sink)).await.unwrap();
        assert_eq!(received, bytes.len() as u64);
        assert_eq!(transfer.progress().delivered_bytes, received);
        assert!(sink.0 == bytes);
        assert_eq!(
            blobs
                .get_by_id(r.id(), Some((8192, 112345)))
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            bytes[8192..112345]
        );
        assert_eq!(
            blobs
                .get(&small, None)
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            sample
        );
        let other = e.sync.space("unrelated").await.unwrap();
        assert!(matches!(
            other.blobs().get(&r, None).await,
            Err(Error::KeyUnavailable)
        ));
    });
}

#[test]
fn last_value_objects_are_bounded_and_do_not_enter_the_file_catalogue() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("preview@example.org"),
                "Desktop",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("previews").await.unwrap();
        d.flush().await;
        let stream = s.stream("app.attachment", 1).unwrap();
        let view = stream.reader().await.unwrap();
        assert!(view.latest(10).await.unwrap().is_none());
        let id = view.replace_object(b"first").await.unwrap();
        let pending = stream.reader().await.unwrap();
        assert!(matches!(pending.latest(4).await, Err(Error::TxTooLarge)));
        let item = pending.latest(5).await.unwrap().unwrap();
        assert!(item.pending);
        assert_eq!(item.id, id);
        assert_eq!(item.data, b"first");
        d.flush().await;
        let page = s.log().read(view.verified(), 4).await.unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].batch.ops.len(), 2);
        let reader = stream.reader().await.unwrap();
        reader.replace_object(b"second").await.unwrap();
        reader.replace_object(b"last").await.unwrap();
        assert_eq!(
            stream
                .reader()
                .await
                .unwrap()
                .latest(4)
                .await
                .unwrap()
                .unwrap()
                .data,
            b"last"
        );
        d.flush().await;
        let other = env
            .second_device(&d, "Mobile", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        other.flush().await;
        let remote = other.sync.space_by_id(s.id()).await.unwrap();
        assert!(remote.blobs().list().await.unwrap().is_empty());
        assert!(remote.list("/").await.unwrap().is_empty());
        let view = remote
            .stream("app.attachment", 1)
            .unwrap()
            .reader()
            .await
            .unwrap();
        let latest = view.latest(4).await.unwrap().unwrap();
        assert_eq!(latest.data, b"last");
        assert!(!latest.pending);
        assert_eq!(latest.through, page.through);
    });
}

#[test]
fn forty_mib_transaction_and_snapshot_use_one_batch_each_and_no_catalogue_rows() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let device = env
            .account(
                &env.person("large-event@example.org"),
                "Writer",
                DeviceOpts::http_only(),
            )
            .await;
        let space = device.sync.space("large state").await.unwrap();
        let sid = space.id();
        device.flush().await;
        let stream = space.stream("large.Database", 1).unwrap();
        let before = stream.reader().await.unwrap().verified();
        device.net.set_offline(true);
        let mut body = data("sqlite image", 40 * 1024 * 1024 + 17);
        let id = stream.guarded(0).append(&body).await.unwrap();
        let pending = space.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].pending_bytes > body.len() as u64);
        drop((stream, space));
        let device = device.restart(&env).await;
        let space = device.sync.space_by_id(sid).await.unwrap();
        let stream = space.stream("large.Database", 1).unwrap();
        let pending = stream.pending_entry(pending[0].intent).await.unwrap();
        assert!(pending.pending && pending.id == id && pending.data == body);
        drop(pending);
        assert!(space.blobs().list().await.unwrap().is_empty());
        device.net.set_offline(false);
        device.flush().await;
        let page = space.log().read(before, 4).await.unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].batch.ops.len(), 2);
        assert!(matches!(
            space.log().open(&page.entries[0], 0).unwrap().1,
            PayloadBody::Meta(_)
        ));
        assert!(matches!(
            space.log().open(&page.entries[0], 1).unwrap().1,
            PayloadBody::Snapshot(_)
        ));
        let reader = stream.reader().await.unwrap();
        let entry = reader.read(0, 1).await.unwrap().pop().unwrap();
        assert!(!entry.pending && entry.id == id && entry.data == body);
        drop(entry);
        body[39 * 1024 * 1024] ^= 1;
        let replacement = stream
            .guarded(0)
            .compact(page.through, &body)
            .await
            .unwrap();
        device.flush().await;
        let second = space.log().read(page.through, 4).await.unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].batch.ops.len(), 2);
        let snapshot = space.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        device.flush().await;
        let cold = env
            .second_device(&device, "Cold", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        cold.flush().await;
        let remote = cold.sync.space_by_id(sid).await.unwrap();
        assert_eq!(remote.log().read(0, 1).await.unwrap().base, snapshot.seq);
        assert!(remote.blobs().list().await.unwrap().is_empty());
        assert!(remote.list("/").await.unwrap().is_empty());
        let r = remote
            .stream("large.Database", 1)
            .unwrap()
            .reader()
            .await
            .unwrap();
        let mut seen = Vec::new();
        r.replay(|e| {
            assert!(e.data == body);
            seen.push((e.id, e.through));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(seen, [(replacement, page.through)]);
    });
}

const SECRET_STREAM: &str = "private.SQL_Names.users";
const CATALOGUE: &str = "private.SQL_Names.catalogue";

async fn entries(space: &Space, label: &str) -> Vec<Entry> {
    space
        .stream(label, 1)
        .unwrap()
        .reader()
        .await
        .unwrap()
        .read(0, 32)
        .await
        .unwrap()
}

#[test]
fn history_break_keeps_old_events_private_rewraps_blobs_and_blocks_stale_pending_writes() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("stream-owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("stream-guest@example.org"),
                "Guest",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86_400));
        let s = owner.sync.space("Shared application").await.unwrap();
        let sid = s.id();
        let log = s.stream(SECRET_STREAM, 1).unwrap();
        let initial_reader = log.reader().await.unwrap();
        assert_eq!(initial_reader.history_generation(), 0);
        let guarded = initial_reader.guarded();
        let preview = s.stream("app.cover", 1).unwrap().reader().await.unwrap();
        preview.replace_object(b"old cover").await.unwrap();
        let secret = b"DELETE FROM old_table WHERE name = 'Cleo'";
        let historical = data("private history", 1_290_000);
        guarded.append(secret).await.unwrap();
        guarded.append(&historical).await.unwrap();
        s.stream(CATALOGUE, 1)
            .unwrap()
            .guarded(0)
            .append(b"old_table")
            .await
            .unwrap();
        let original = s
            .blobs()
            .put(
                "visible attachment",
                PutSource::Bytes(b"hello world".to_vec()),
                "text/plain",
            )
            .await
            .unwrap();
        owner.flush().await;
        let anchor = log.reader().await.unwrap().verified();
        let initial = s.checkpoint_now().await.unwrap();
        assert_eq!(initial.seq, anchor);
        let writer = env
            .second_device(
                &owner,
                "Offline",
                DeviceOpts::http_only(),
                KeyChoice::Primary,
            )
            .await;
        writer.flush().await;
        let old = writer.sync.space_by_id(sid).await.unwrap();
        let stale = old.stream(SECRET_STREAM, 1).unwrap().guarded(0);
        assert_eq!(stale.reader().await.unwrap().verified(), anchor);
        writer.net.set_offline(true);
        let stale_log_id = stale.append(&historical).await.unwrap();
        let stale_cat_id = old
            .stream(CATALOGUE, 1)
            .unwrap()
            .guarded(0)
            .append(b"recover-only")
            .await
            .unwrap();
        let embedded = old
            .blobs()
            .put(
                "pending attachment",
                PutSource::Bytes(b"first sent after grant".to_vec()),
                "text/plain",
            )
            .await
            .unwrap();
        let unguarded = old.stream("ordinary", 1).unwrap();
        unguarded.append(&embedded.to_bytes()).await.unwrap();
        let delayed_large = data("pending event", 1_231_000);
        unguarded.append(&delayed_large).await.unwrap();
        let queued = old.pending().await.unwrap();
        assert_eq!(queued.len(), 5);
        assert!(queued.iter().all(|draft| draft.staged_files == 1));
        let mut file = writer
            .sync
            .export_pending_files(sid, queued[2].intent)
            .await
            .unwrap();
        let (name, bytes) = file.pop().unwrap();
        assert_eq!(name, "unsynced-blob.bin");
        assert_eq!(bytes, b"first sent after grant");
        let reader = stale.reader().await.unwrap();
        assert_eq!(reader.generation_at(anchor + 1), Some(0));
        assert_eq!(reader.generation_at(anchor + 6), None);

        let invitation = s
            .share(
                "/",
                opts(
                    &guest.person.email,
                    Role::Writer,
                    false,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            guest
                .sync
                .accept_invite(&invitation.link, None)
                .await
                .unwrap(),
            sid
        );
        owner.flush().await;
        let joined = eventually(
            &[&owner, &guest],
            "new catalogue for the history-free grant",
            || async {
                let joined = guest.sync.space_by_id(sid).await.ok()?;
                let reader = joined
                    .stream(SECRET_STREAM, 1)
                    .unwrap()
                    .reader()
                    .await
                    .ok()?;
                (reader.verified() > anchor).then_some(joined)
            },
        )
        .await;
        assert_eq!(log.reader().await.unwrap().history_floor(), anchor);
        assert!(
            matches!(guarded.append(secret).await, Err(Error::InvalidArgument(m)) if m == "history_changed")
        );
        assert!(
            matches!(log.guarded(0).compact(anchor, secret).await, Err(Error::InvalidArgument(m)) if m == "history_changed")
        );
        assert_eq!(
            joined
                .stream(SECRET_STREAM, 1)
                .unwrap()
                .reader()
                .await
                .unwrap()
                .history_floor(),
            anchor
        );
        assert!(entries(&joined, SECRET_STREAM).await.is_empty());
        assert!(entries(&joined, CATALOGUE).await.is_empty());
        assert!(entries(&joined, "app.cover").await.is_empty());
        assert!(
            matches!(preview.replace_object(b"stale").await, Err(Error::InvalidArgument(m)) if m == "history_changed")
        );
        let visible = joined.blobs().list().await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id(), original.id());
        assert_ne!(visible[0], original);
        assert_eq!(
            joined
                .blobs()
                .get(&original, Some((6, 11)))
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            b"world"
        );

        writer.net.set_offline(false);
        writer.flush().await;
        let blocked = old.pending().await.unwrap();
        assert_eq!(blocked.len(), 2);
        for (i, p) in blocked.iter().enumerate() {
            assert_eq!(p.intent, queued[i].intent);
            assert_eq!(
                p.blocked.as_ref().map(|code| code.as_str()),
                Some("history_changed")
            );
            assert_eq!(p.staged_files, 1);
            let mut exported = writer
                .sync
                .export_pending_files(sid, p.intent)
                .await
                .unwrap();
            assert_eq!(exported.len(), 1);
            let (name, bytes) = exported.pop().unwrap();
            assert_eq!(name, "unsynced-change.bin");
            assert!(
                bytes
                    == if i == 0 {
                        historical.as_slice()
                    } else {
                        b"recover-only"
                    }
            );
        }
        let backup = writer
            .sync
            .pending_stream_entry(sid, blocked[0].intent)
            .await
            .unwrap();
        assert!(backup.pending && backup.id == stale_log_id && backup.data == historical);
        let catalogue = old.stream(CATALOGUE, 1).unwrap();
        assert!(matches!(
            catalogue.pending_entry(blocked[0].intent).await,
            Err(Error::NotFound)
        ));
        let backup = catalogue.pending_entry(blocked[1].intent).await.unwrap();
        assert!(backup.pending && backup.id == stale_cat_id && backup.data == b"recover-only");
        writer.sync.retry_blocked().await.unwrap();
        writer.flush().await;
        assert_eq!(old.pending().await.unwrap().len(), 2);
        assert_eq!(entries(&old, SECRET_STREAM).await.len(), 2);
        guest.flush().await;
        assert!(entries(&joined, SECRET_STREAM).await.is_empty());
        assert!(entries(&joined, CATALOGUE).await.is_empty());
        let events = entries(&joined, "ordinary").await;
        assert_eq!(events.len(), 2);
        assert!(events[1].data == delayed_large);
        let old_reference = BlobRef::from_bytes(&events[0].data).unwrap();
        assert_eq!(old_reference, embedded);
        assert_eq!(
            joined
                .blobs()
                .get(&old_reference, None)
                .await
                .unwrap()
                .read_to_end()
                .await
                .unwrap(),
            b"first sent after grant"
        );
        let blobs = joined.blobs().list().await.unwrap();
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[1].id(), embedded.id());
        assert_ne!(blobs[1], embedded);

        owner.flush().await;
        let active = log.guarded(anchor);
        active.append(b"post-grant").await.unwrap();
        active.compact(anchor, b"current state").await.unwrap();
        owner.flush().await;
        assert_eq!(s.blobs().list().await.unwrap().len(), 2);
        let latest = s.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        owner.flush().await;
        guest.flush().await;
        for (member, history) in [(&owner, true), (&guest, false)] {
            let cold = env
                .second_device(member, "Fresh", DeviceOpts::http_only(), KeyChoice::Primary)
                .await;
            cold.flush().await;
            let cold_space = cold.sync.space_by_id(sid).await.unwrap();
            assert_eq!(cold_space.log().read(0, 1).await.unwrap().base, latest.seq);
            assert_eq!(cold_space.blobs().list().await.unwrap().len(), 2);
            assert_eq!(
                cold_space
                    .blobs()
                    .get_by_id(original.id(), None)
                    .await
                    .unwrap()
                    .read_to_end()
                    .await
                    .unwrap(),
                b"hello world"
            );
            assert_eq!(
                entries(&cold_space, CATALOGUE).await.len(),
                usize::from(history)
            );
            let reader = cold_space
                .stream(SECRET_STREAM, 1)
                .unwrap()
                .reader()
                .await
                .unwrap();
            assert_eq!(reader.history_floor(), anchor);
            let generation = reader.history_generation();
            assert!(generation > 0);
            assert_eq!(reader.generation_at(0), None);
            assert_eq!(reader.generation_at(anchor), history.then_some(0));
            assert_eq!(reader.generation_at(anchor + 1), Some(generation));
            assert_eq!(reader.generation_at(reader.verified() + 1), None);
            let all = reader.read(0, 8).await.unwrap();
            let start = if history {
                assert_eq!(all.len(), 4);
                assert!(all[0].data == secret && all[1].data == historical);
                2
            } else {
                assert_eq!(all.len(), 2);
                0
            };
            assert_eq!(all[start].data, b"post-grant");
            assert_eq!(all[start + 1].data, b"current state");
            let mut projected = Vec::new();
            reader
                .replay(|e| {
                    projected.push(e.data.clone());
                    Ok(())
                })
                .await
                .unwrap();
            assert!(projected == [b"current state".to_vec(), b"post-grant".to_vec()]);
        }

        // An ordinary rotation does not sever, move or implicitly compact a stream.
        s.remove_member(guest.account()).await.unwrap();
        owner.flush().await;
        assert_eq!(log.reader().await.unwrap().history_floor(), anchor);
        active.append(b"after rotation").await.unwrap();
        owner.flush().await;
        assert_eq!(entries(&s, SECRET_STREAM).await.len(), 5);
        active.compact(latest.seq, b"new state").await.unwrap();
        owner.flush().await;
        let kept = entries(&s, SECRET_STREAM).await;
        assert_eq!(kept.len(), 4);
        assert!(kept[0].data == secret && kept[1].data == historical);
        assert_eq!(kept[2].data, b"after rotation");
        assert_eq!(kept[3].data, b"new state");
    });
}
