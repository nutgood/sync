//! Checkpoints, truncation, bootstrapping, objections and quotas (C-20.3 E-20, E-21,
//! E-22).

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use fsync_client::{Event, KeyChoice, MetaValue, PutSource, Role};
use fsync_e2e::{
    Action, DeviceOpts, Matcher, TamperHandle, TestEnv, calls, coverage, eventually, run_local,
};
use fsync_proto::ErrorCode;

use crate::sharing::{invite_and_join, wait_read};
use crate::util::{data, put, read};

const DAY: Duration = Duration::from_secs(86_400);
const MIB: usize = 1 << 20;

/// Records the `oldest_seq` of every `GET /v1/spaces/{id}` summary `net` sees.
fn watch_oldest(net: &TamperHandle) -> Rc<Cell<u64>> {
    let c = Rc::new(Cell::new(0));
    let c2 = c.clone();
    net.on_http(Matcher::call(calls::SPACE_GET), move |_, resp| {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body)
            && let Some(o) = v["oldest_seq"].as_u64()
        {
            c2.set(o);
        }
        Action::Keep
    });
    c
}

/// Writes `n` files, one batch each, then lets the checkpoint cadence fire (C-12.1: the
/// jitter of up to 30 s is measured on the shared clock).
async fn write_batches(
    env: &TestEnv,
    d: &fsync_e2e::TestDevice,
    s: &fsync_client::Space,
    from: usize,
    n: usize,
) {
    for i in from..from + n {
        put(s, &format!("/f{i}.txt"), format!("file {i}").as_bytes()).await;
        d.flush().await;
    }
    env.advance(Duration::from_secs(31));
    d.flush().await;
}

/// C-20.3 E-20 `checkpoint_truncate_bootstrap`: spec 6.7 (checkpoint every N batches,
/// truncation after the window), C-9.7 (bootstrap from a checkpoint; a stale device gets
/// `seq_truncated`, loads the checkpoint and its pending ops still apply).
#[test]
fn checkpoint_truncate_bootstrap() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let o = DeviceOpts {
            checkpoint_every_batches: 20,
            ..DeviceOpts::default()
        };
        let d1 = env.account(&alice, "D1", o).await;
        let s = d1.sync.space("ckpt").await.unwrap();
        d1.flush().await;
        let sid = s.id();
        // The stale device follows the space early, then goes offline with a pending op.
        let d2 = env
            .second_device(&d1, "D2", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let s2 = d2.sync.space("ckpt").await.unwrap();
        d2.flush().await;
        d2.net.set_offline(true);
        put(&s2, "/stale.txt", b"written while offline").await;

        write_batches(&env, &d1, &s, 0, 25).await;
        write_batches(&env, &d1, &s, 25, 25).await;
        let cps = s.checkpoints().await.expect("checkpoints");
        assert!(cps.len() >= 2, "a checkpoint every 20 batches: {cps:?}");
        assert!(cps.iter().all(|c| c.objections == 0));
        let newest = cps.iter().map(|c| c.seq).max().unwrap();
        assert!(newest >= 40);

        // Truncation after the window.
        let oldest = watch_oldest(&d1.net);
        // server.md S-9.7.2: past the 7-day checkpoint window, and past the 90 days that
        // the stale device's recorded position holds the log for.
        env.advance(91 * DAY);
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        d1.flush().await;
        let o = eventually(&[&d1], "oldest_seq > 1", || async {
            (oldest.get() > 1).then_some(oldest.get())
        })
        .await;
        assert!(o > 1);

        // A new device bootstraps from the checkpoint and reads every file.
        let d3 = env
            .second_device(&d1, "D3", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s3 = d3.sync.space("ckpt").await.unwrap();
        assert_eq!(s3.id(), sid);
        for i in [0usize, 7, 24, 25, 49] {
            let p = format!("/f{i}.txt");
            let got = eventually(&[&d3], &p, || async { read(&s3, &p).await }).await;
            assert_eq!(got, format!("file {i}").as_bytes());
        }
        for i in 0..50 {
            assert!(
                s3.node(&format!("/f{i}.txt")).await.unwrap().is_some(),
                "f{i}"
            );
        }
        assert!(
            d3.net.count(calls::CHECKPOINTS) >= 1,
            "bootstrapped via GET .../checkpoints"
        );

        // The stale device returns: seq_truncated → checkpoint → its pending op applies.
        let truncated = Rc::new(Cell::new(0));
        let t2 = truncated.clone();
        d2.net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                if serde_json::from_slice::<serde_json::Value>(&resp.body)
                    .is_ok_and(|v| v["code"] == "seq_truncated")
                {
                    t2.set(t2.get() + 1);
                }
                Action::Keep
            });
        let ckpt_calls = d2.net.count(calls::CHECKPOINTS);
        d2.net.set_offline(false);
        d2.flush().await;
        assert!(
            s2.pending().await.unwrap().is_empty(),
            "pending op committed: {:?}",
            s2.pending().await.unwrap()
        );
        assert_eq!(
            read(&s2, "/f49.txt").await.as_deref(),
            Some(&b"file 49"[..])
        );
        assert_eq!(
            wait_read(&d1, sid, "/stale.txt").await,
            b"written while offline"
        );
        // C-9.7: truncation below its position is learned from `seq_truncated` or from the
        // summary's `oldest_seq`; either way the device loads a checkpoint.
        assert!(
            truncated.get() >= 1 || d2.net.count(calls::CHECKPOINTS) > ckpt_calls,
            "the stale device bootstrapped from a checkpoint"
        );
        let mut all = d1.calls();
        all.extend(d3.calls());
        for c in coverage::E20 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-21 `checkpoint_objection`: spec 6.7 (members verify checkpoints and object to a
/// false one; a checkpoint with an objection does not allow truncation), C-12.4.
#[test]
fn checkpoint_objection() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let mut alice = env
            .account(
                &env.person("alice@example.org"),
                "A1",
                DeviceOpts::default(),
            )
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "B1", DeviceOpts::default())
            .await;
        env.advance(31 * DAY);
        let s = alice.sync.space("obj").await.unwrap();
        for i in 0..5 {
            put(&s, &format!("/o{i}.txt"), b"o").await;
        }
        alice.flush().await;
        let sid = invite_and_join(&alice, &s, "/", &bob, Role::Writer, "/o0.txt").await;
        let bs = bob.sync.space_by_id(sid).await.unwrap();
        put(&bs, "/bob.txt", b"bob").await;
        bob.flush().await;
        alice.flush().await;

        let objections = Rc::new(Cell::new(0));
        let o2 = objections.clone();
        bob.net.on_request(Matcher::append(), move |_| {
            o2.set(o2.get() + 1);
            None
        });
        let cp = s
            .debug_checkpoint_with_state_hash([0xee; 32])
            .await
            .expect("false checkpoint written");
        // Bob verifies it against his tree and appends an `objection`.
        eventually(&[&bob], "Bob objects", || async {
            (objections.get() >= 1).then_some(())
        })
        .await;
        alice
            .wait_event(|e| matches!(e, Event::CheckpointObjection { space, .. } if *space == sid))
            .await;
        let listed = s.checkpoints().await.unwrap();
        let c = listed
            .iter()
            .find(|c| c.keyring_n == cp.keyring_n)
            .expect("listed");
        assert!(c.objections >= 1, "objection listed: {listed:?}");

        // The log behind an objected checkpoint is kept.
        let oldest = watch_oldest(&bob.net);
        env.advance(8 * DAY);
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        bob.flush().await;
        assert_eq!(
            oldest.get(),
            1,
            "no truncation behind an objected checkpoint"
        );
        let mut all = alice.calls();
        all.extend(bob.calls());
        for c in coverage::E21 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-22 `quota_and_writer_limits`: spec 11 (quota, reservations), 11.4 (over quota:
/// small ops within 1 MiB/day, tombstone + tree delete always free), C-16.4 (blocked
/// queue), C-16.5 (`cancel_pending` unblocks it).
#[test]
fn quota_and_writer_limits() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let mut d = env
            .account(
                &env.person("alice@example.org"),
                "D1",
                DeviceOpts::default(),
            )
            .await;
        env.server
            .set_account_quota(d.account().0, 8 * MIB as u64)
            .await;
        let s = d.sync.space("quota").await.unwrap();
        let n6 = put(&s, "/six.bin", &data("six", 6 * MIB)).await;
        n6.write(
            PutSource::Bytes(b"small second version".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
        d.flush().await;
        assert!(s.pending().await.unwrap().is_empty(), "6 MiB fits in 8 MiB");

        // 4 MiB more does not: the intent blocks and stops the queue.
        put(&s, "/four.bin", &data("four", 4 * MIB)).await;
        let n6m = s.node("/six.bin").await.unwrap().unwrap();
        n6m.meta()
            .set("k", MetaValue::Text("queued behind".into()))
            .await
            .unwrap();
        let _ = d.try_flush().await;
        let ev = d
            .wait_event(|e| matches!(e, Event::WriteBlocked { .. }))
            .await;
        let Event::WriteBlocked { intent, code, .. } = ev else {
            unreachable!()
        };
        assert_eq!(code, ErrorCode::QuotaExceeded);
        assert_eq!(
            s.pending().await.unwrap().len(),
            2,
            "the meta op waits behind it"
        );
        // C-16.5: cancelling the blocked intent unblocks the queue.
        s.cancel_pending(intent).await.expect("cancel");
        d.flush().await;
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(
            n6m.meta().get("k").await.unwrap(),
            Some(MetaValue::Text("queued behind".into()))
        );
        assert!(s.node("/four.bin").await.unwrap().is_none());

        // Over quota (1 MiB < 6 MiB used): small ops still commit, a new put is blocked.
        env.server
            .set_account_quota(d.account().0, MIB as u64)
            .await;
        n6m.meta()
            .set("k", MetaValue::Text("over quota".into()))
            .await
            .unwrap();
        d.flush().await;
        assert!(
            s.pending().await.unwrap().is_empty(),
            "a small meta op commits"
        );
        put(&s, "/more.bin", &data("more", 300_000)).await;
        let _ = d.try_flush().await;
        let ev = d
            .wait_event(|e| matches!(e, Event::WriteBlocked { .. }))
            .await;
        let Event::WriteBlocked { intent, code, .. } = ev else {
            unreachable!()
        };
        assert_eq!(code, ErrorCode::QuotaExceeded);
        s.cancel_pending(intent).await.unwrap();
        d.flush().await;

        // Exhaust the 1 MiB/day small-op allowance with large meta batches.
        let mut blocked = None;
        for round in 0..4 {
            let mut tx = s.tx();
            for f in 0..250 {
                tx.meta_set(
                    n6m.id(),
                    &format!("bulk{round}-{f}"),
                    MetaValue::Bytes(vec![round as u8; 3000]),
                );
            }
            tx.commit().await.expect("tx");
            let _ = d.try_flush().await;
            if let Some(Event::WriteBlocked { intent, code, .. }) = d
                .drain_events()
                .into_iter()
                .find(|e| matches!(e, Event::WriteBlocked { .. }))
            {
                assert_eq!(code, ErrorCode::QuotaExceeded);
                blocked = Some(intent);
                break;
            }
        }
        let blocked = blocked.expect("the allowance runs out");
        s.cancel_pending(blocked).await.unwrap();
        // A delete (tombstone + tree delete) of a file with versions is free.
        n6.delete().await.expect("delete");
        d.flush().await;
        assert!(
            s.pending().await.unwrap().is_empty(),
            "delete committed over quota"
        );
        assert!(s.node("/six.bin").await.unwrap().is_none());

        let u = d.sync.usage().await.unwrap();
        assert_eq!(u.account.quota, MIB as u64);
        assert!(u.account.used > u.account.quota);
        let su = s.usage().await.unwrap();
        assert!(
            su.writers
                .iter()
                .any(|w| w.account_id == d.account() && w.bytes > 0)
        );

        // Bob, a writer limited to 1 MiB (spec 7.3, 11.3): his 2 MiB write is blocked with
        // `quota_exceeded` although the owner has room; cancelling unblocks his queue.
        env.server
            .set_account_quota(d.account().0, 100 * MIB as u64)
            .await;
        put(&s, "/quota-probe.txt", b"probe").await;
        d.flush().await;
        assert!(s.pending().await.unwrap().is_empty(), "back under quota");
        let mut bob = env
            .account(&env.person("bob@example.org"), "B1", DeviceOpts::default())
            .await;
        env.advance(31 * DAY);
        let sid = invite_and_join(&d, &s, "/", &bob, Role::Writer, "/quota-probe.txt").await;
        s.set_writer_limit(bob.account(), Some(MIB as u64))
            .await
            .expect("writer limit");
        d.flush().await;
        let bs = bob.sync.space_by_id(sid).await.unwrap();
        bob.flush().await;
        put(&bs, "/bob-big.bin", &data("bob-big", 2 * MIB)).await;
        let bn = put(&bs, "/bob-small.txt", b"after the blocked one").await;
        let _ = bob.try_flush().await;
        let ev = bob
            .wait_event(|e| matches!(e, Event::WriteBlocked { .. }))
            .await;
        let Event::WriteBlocked { intent, code, .. } = ev else {
            unreachable!()
        };
        assert_eq!(code, ErrorCode::QuotaExceeded, "writer limit");
        assert_eq!(bs.pending().await.unwrap().len(), 2);
        bs.cancel_pending(intent).await.expect("cancel");
        bob.flush().await;
        assert!(bs.pending().await.unwrap().is_empty(), "queue unblocked");
        assert_eq!(bn.read_all().await.unwrap(), b"after the blocked one");
        let su = s.usage().await.unwrap();
        let w = su
            .writers
            .iter()
            .find(|w| w.account_id == bob.account())
            .expect("Bob listed");
        assert_eq!(w.limit, Some(MIB as u64));
        assert!(w.bytes < MIB as u64);
        d.assert_called(coverage::E22);
    });
}

/// Run with `cargo test --locked -p fsync-e2e --test e2e drive_checkpoint_proof -- --nocapture`.
#[test]
fn drive_checkpoint_proof() {
    run_local(drive_recovery(false));
}

/// Exercise the boundary where the next log batch is still available but C1 is gone.
#[test]
fn returning_device_released_checkpoint() {
    run_local(drive_recovery(true));
}

/// Inspect the closed replica's persisted checkpoint and verified position.
async fn stored_position(
    device: &fsync_e2e::StoppedDevice,
    space: fsync_client::SpaceId,
) -> (u64, u64) {
    use fsync_client::{
        LocalStore,
        store::{SpaceRecord, table},
    };
    use fsync_client_native::FileStore;
    let store = FileStore::open(device.dir.path()).unwrap();
    let bytes = store.get(table::SPACE, &space.0).await.unwrap().unwrap();
    let record: SpaceRecord = fsync_proto::codec::from_slice(&bytes).unwrap();
    (record.tree_base.unwrap().seq, record.seq)
}

async fn drive_recovery(reopen: bool) {
    let env = TestEnv::default_env().await;
    // Foreground flushes also run the checkpoint timer. After the 91-day
    // jump a short random delay could add a third checkpoint between the
    // two this test publishes, and the returning device would retain it.
    let opts = DeviceOpts {
        compact_pages: true,
        checkpoint_every_ms: u64::MAX,
        run: false,
        ..DeviceOpts::http_only()
    };
    let writer = env
        .account(&env.person("drive@example.org"), "writer", opts.clone())
        .await;
    let space = writer.sync.space("drive").await.unwrap();
    let oldest = watch_oldest(&writer.net);
    let folder = space.mkdir("/photos").await.unwrap();
    let original = data("drive-photo", MIB);
    let photo = put(&space, "/photos/original.bin", &original).await;
    photo
        .meta()
        .set("caption", MetaValue::Text("Sunrise".into()))
        .await
        .unwrap();
    write_batches(&env, &writer, &space, 0, 24).await;
    // Keep several leaves outside the fresh device's initial working set.
    let archive = space.node("/f23.txt").await.unwrap().unwrap();
    let mut tx = space.tx();
    for i in 0..128 {
        tx.meta_set(
            archive.id(),
            &format!("frame{i:03}"),
            MetaValue::Bytes(vec![i; 3000]),
        );
    }
    tx.commit().await.unwrap();
    writer.flush().await;
    assert!(space.pending().await.unwrap().is_empty());
    assert_eq!(oldest.get(), 1);
    println!(
        "Committed /photos/original.bin ({} bytes), its caption and 24 text files",
        original.len()
    );

    let c1 = space.checkpoint_now().await.unwrap();
    assert_eq!(c1.seq, space.info().await.unwrap().seq);
    assert!(
        space
            .checkpoints()
            .await
            .unwrap()
            .iter()
            .any(|c| c.keyring_n == c1.keyring_n && c.objections == 0)
    );
    println!("Signed C1 at seq {}", c1.seq);
    env.advance(91 * DAY);
    env.server.run_maintenance_once().await;
    writer.flush().await;
    assert_eq!(oldest.get(), c1.seq + 1);
    println!(
        "After 91 test days and maintenance, oldest_seq={} (entire original log removed)",
        oldest.get()
    );

    let replica = env
        .second_device(&writer, "fresh", opts, KeyChoice::Primary)
        .await;
    assert_ne!(replica.dir.path(), writer.dir.path());
    replica.flush().await;
    let restored = replica.sync.space_by_id(space.id()).await.unwrap();
    assert_eq!(restored.info().await.unwrap().seq, c1.seq);
    assert_eq!(
        restored.node("/photos").await.unwrap().unwrap().id(),
        folder.id()
    );
    let file = restored
        .node("/photos/original.bin")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(file.id(), photo.id());
    assert_eq!(
        file.meta().get("caption").await.unwrap(),
        Some(MetaValue::Text("Sunrise".into()))
    );
    let reads = replica.net.count(calls::CHUNKS_READ);
    assert!(file.read_all().await.unwrap() == original);
    assert!(replica.net.count(calls::CHUNKS_READ) > reads);
    assert!(replica.net.count(calls::CHECKPOINTS) > 0);
    println!(
        "Approved fresh device recovered C1, verified directory, file ID and caption, downloaded and matched all {} bytes",
        original.len()
    );

    // Leave the rest of C1 unvisited and persist a verified tail above that base.
    put(&space, "/photos/later.txt", b"after C1").await;
    writer.flush().await;
    replica.flush().await;
    assert_eq!(
        read(&restored, "/photos/later.txt").await.unwrap(),
        b"after C1"
    );
    let position = restored.info().await.unwrap().seq;
    assert!(position > c1.seq);
    println!("Fresh device synced later write at seq {position}");

    if !reopen {
        return;
    }

    // The server records GET /log?after=position before the connection breaks.
    // Lose only the response, so the replica stays at exactly that position.
    archive
        .meta()
        .set("frame064", MetaValue::Text("edited".into()))
        .await
        .unwrap();
    writer.flush().await;
    let disconnected = Rc::new(Cell::new(false));
    let seen = disconnected.clone();
    replica
        .net
        .on_http(Matcher::call(calls::LOG_GET), move |req, _| {
            assert!(req.url.contains(&format!("?after={position}&")));
            seen.set(true);
            Action::Drop
        });
    let _ = replica.try_flush().await;
    assert!(disconnected.get());
    assert_eq!(restored.info().await.unwrap().seq, position);
    drop(file);
    drop(restored);
    let mut stopped = replica.stop().await;
    assert_eq!(
        stored_position(&stopped, space.id()).await,
        (c1.seq, position)
    );
    stopped.net = TamperHandle::default();

    put(&space, "/final.txt", b"at C2").await;
    writer.flush().await;
    let c2 = space.checkpoint_now().await.unwrap();
    assert!(c2.seq > position + 1);
    env.advance(8 * DAY);
    env.server.run_maintenance_once().await;
    writer.flush().await;
    assert_eq!(oldest.get(), position + 1);
    let listed = space.checkpoints().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].keyring_n, c2.keyring_n);
    assert_eq!(listed[0].objections, 0);
    println!(
        "After 8 more test days, only C2 at seq {} remains, oldest_seq={} pinned by returning device",
        c2.seq,
        oldest.get()
    );

    // Evict encrypted checkpoint objects and pages while preserving the verified
    // position, overlay and batch log. A warm C1 cache would hide a broken recovery.
    {
        use fsync_client::{BlobKind, LocalStore};
        let store = fsync_client_native::FileStore::open(stopped.dir.path()).unwrap();
        let pages = store.blob_list(BlobKind::Page).await.unwrap();
        assert!(!pages.is_empty());
        for id in pages {
            store.blob_delete(BlobKind::Page, &id).await.unwrap();
        }
        assert!(store.blob_list(BlobKind::Page).await.unwrap().is_empty());
    }
    let returning = stopped.start(&env).await;
    returning.flush().await;
    let reopened = returning.sync.space_by_id(space.id()).await.unwrap();
    assert_eq!(reopened.info().await.unwrap().seq, c2.seq);
    let lookups = returning.net.count(calls::CHECKPOINTS);
    assert!(lookups > 0);
    assert!(returning.net.count(calls::CHUNKS_READ) > 0);
    assert_eq!(read(&reopened, "/f23.txt").await.unwrap(), b"file 23");
    assert_eq!(
        read(&reopened, "/photos/later.txt").await.unwrap(),
        b"after C1"
    );
    let updated = reopened.node("/f23.txt").await.unwrap().unwrap();
    assert_eq!(
        updated.meta().get("frame064").await.unwrap(),
        Some(MetaValue::Text("edited".into()))
    );
    assert_eq!(read(&reopened, "/final.txt").await.unwrap(), b"at C2");
    drop(updated);
    drop(reopened);
    let stopped = returning.stop().await;
    assert_eq!(
        stored_position(&stopped, space.id()).await,
        (c2.seq, c2.seq)
    );
    println!("Persisted C2 as the new tree base (checkpoint list requests on return: {lookups})");
    let restart = stopped.start(&env).await;
    restart.flush().await;
    let from_c2 = restart.sync.space_by_id(space.id()).await.unwrap();
    assert_eq!(from_c2.info().await.unwrap().seq, c2.seq);
    assert_eq!(read(&from_c2, "/final.txt").await.unwrap(), b"at C2");
    assert_eq!(
        read(&from_c2, "/photos/later.txt").await.unwrap(),
        b"after C1"
    );
    assert_eq!(read(&from_c2, "/f23.txt").await.unwrap(), b"file 23");
    println!("Returning device reopened from C2 and verified original, tail and newer files");
}
