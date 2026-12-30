//! Offline selections against the fake instance, without the ordinary cache.
use pollster::block_on;

use super::*;
use crate::invites::tests::{join, opts};
use crate::objects::tests::{data, setup};
use crate::testing::fake::FakeServer;
use crate::testing::flows::{server, signed_up};
use crate::testing::{CountingStore, TestIdTokens, config};
use crate::{Delivery, Host, LocalStore, PutOptions, PutSource};

const EMAIL: &str = "sara@example.org";
const LIMIT: u64 = 32 << 20;

fn open(srv: &FakeServer, store: &CountingStore, limit: u64) -> Sync {
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new(EMAIL));
    let mut cfg = config("laptop");
    cfg.policy.cache_limit_bytes = 0;
    cfg.policy.pin_limit_bytes = limit;
    block_on(Sync::open(cfg, host)).unwrap()
}

fn device(limit: u64) -> (FakeServer, CountingStore, Sync, Space) {
    let srv = server();
    let store = CountingStore::default();
    let sync = open(&srv, &store, limit);
    signed_up(&sync);
    let space = block_on(sync.create_space("drive")).unwrap();
    block_on(sync.flush()).unwrap();
    (srv, store, sync, space)
}

async fn put(s: &Space, path: &str, bytes: &[u8]) -> Node {
    s.put(
        path,
        PutSource::Bytes(bytes.to_vec()),
        PutOptions::default(),
    )
    .await
    .unwrap()
}

async fn held(store: &CountingStore) -> BTreeSet<[u8; 32]> {
    store
        .blob_list(BlobKind::Pinned)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

#[test]
fn pending_folder_and_direct_pin_survive_rename_ack_and_restart() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let bytes = data(6, 1_500_000);
        let note = put(&space, "/trip/note", b"gate 11").await;
        let file = put(&space, "/trip/map", &bytes).await;
        let pin = space.pin("/trip", true).await.unwrap().unwrap();
        assert_eq!(pin.files, 2);
        assert_eq!(pin.bytes, bytes.len() as u64 + 7);
        assert_eq!(pin.state, PinState::Ready);
        assert_eq!(
            note.pin_status(),
            Some(PinStatus {
                direct: false,
                state: PinState::Ready
            })
        );
        let original = sync.pin_usage();
        assert!(original.0 > bytes.len() as u64);
        assert_eq!(original.1, LIMIT);
        file.pin(true).await.unwrap();
        assert_eq!(sync.pin_usage(), original);
        assert!(file.pin_status().unwrap().direct);
        space.pin("/trip", false).await.unwrap();
        assert!(note.pin_status().is_none());
        assert!(file.pin_status().unwrap().direct);
        file.rename("roads").await.unwrap();
        sync.flush().await.unwrap();
        assert_eq!(sync.pins().unwrap()[0].state, PinState::Ready);
        assert!(store.blob_list(BlobKind::Cache).await.unwrap().is_empty());
        let id = space.id();
        drop((space, sync, file, note));

        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        let sync = open(&srv, &store, LIMIT);
        let space = sync.space_by_id(id).await.unwrap();
        let f = space.node("/trip/roads").await.unwrap().unwrap();
        assert_eq!(
            f.pin_status(),
            Some(PinStatus {
                direct: true,
                state: PinState::Ready
            })
        );
        assert_eq!(f.read_all().await.unwrap(), bytes);
        assert_eq!(
            f.read(Some((22, 4096))).read_to_end().await.unwrap(),
            bytes[22..4096]
        );
        assert!(f.pin(false).await.unwrap().is_none());
        assert!(held(&store).await.is_empty());
        assert_eq!(sync.pin_usage().0, 0);
        assert!(sync.pins().unwrap().is_empty());
    });
}

#[test]
fn growth_cannot_publish_a_partial_pin_or_block_a_flush() {
    let (_srv, store, sync, space) = device(64 << 10);
    block_on(async {
        let file = put(&space, "/small", &data(11, 9000)).await;
        let huge = put(&space, "/large", &data(12, 90_000)).await;
        sync.flush().await.unwrap();
        file.pin(true).await.unwrap();
        let original = held(&store).await;
        assert!(!original.is_empty());
        assert!(matches!(
            huge.pin(true).await,
            Err(Error::InvalidArgument(_))
        ));
        assert_eq!(held(&store).await, original);
        assert_eq!(sync.pins().unwrap().len(), 1);

        file.write(PutSource::Bytes(data(13, 80_000)), PutOptions::default())
            .await
            .unwrap();
        sync.flush().await.unwrap();
        let p = sync.pins().unwrap()[0];
        assert_eq!(p.state, PinState::TooLarge);
        assert_eq!(p.bytes, 9000);
        assert_eq!(held(&store).await, original);
        file.write(PutSource::Bytes(data(14, 11_000)), PutOptions::default())
            .await
            .unwrap();
        sync.flush().await.unwrap();
        assert_eq!(file.pin_status().unwrap().state, PinState::Ready);
        assert_eq!(sync.pins().unwrap()[0].bytes, 11_000);
        assert!(held(&store).await.is_disjoint(&original));
        file.delete().await.unwrap();
        sync.flush().await.unwrap();
        assert!(sync.pins().unwrap().is_empty());
        assert!(held(&store).await.is_empty());
    });
}

#[test]
fn startup_sweeps_interrupted_writes_and_repairs_missing_shared_bytes() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let file = put(&space, "/work/x", &data(5, 42_000)).await;
        sync.flush().await.unwrap();
        file.pin(true).await.unwrap();
        space.pin("/work", true).await.unwrap();
        let saved = held(&store).await;
        let lost = saved.first().unwrap();
        drop((file, space, sync));
        store.blob_delete(BlobKind::Pinned, lost).await.unwrap();
        store
            .blob_put(BlobKind::Pinned, &[77; 32], b"orphan")
            .await
            .unwrap();

        let sync = open(&srv, &store, LIMIT);
        assert!(!held(&store).await.contains(&[77; 32]));
        assert_eq!(sync.pins().unwrap().len(), 2);
        assert!(
            sync.pins()
                .unwrap()
                .iter()
                .all(|p| p.state == PinState::Unavailable)
        );
        sync.refresh_pins().await.unwrap();
        assert!(
            sync.pins()
                .unwrap()
                .iter()
                .all(|p| p.state == PinState::Ready)
        );
        assert_eq!(held(&store).await, saved);
    });
}

#[test]
fn quota_and_mid_download_failure_preserve_other_pins() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let a = put(&space, "/a", &data(99, 16_000)).await;
        let b = put(&space, "/b", &data(100, 1_100_000)).await;
        sync.flush().await.unwrap();
        a.pin(true).await.unwrap();
        let initial = held(&store).await;
        let reads = Rc::new(Cell::new(0));
        let count = reads.clone();
        srv.set_break_after(move |req| {
            if !req.url.ends_with("/chunks/read") {
                return false;
            }
            count.set(count.get() + 1);
            count.get() > 1
        });
        assert!(b.pin(true).await.is_err());
        assert!(reads.get() > 1);
        srv.set_break_after(|_| false);
        // Its manifest waits for another attempt, but a full disk needs it.
        assert!(held(&store).await.is_superset(&initial));
        store.commit_quota.set(true);
        assert!(matches!(
            b.pin(true).await,
            Err(Error::Store(StoreError::QuotaExceeded))
        ));
        store.commit_quota.set(false);
        sync.refresh_pins().await.unwrap();
        assert_eq!(held(&store).await, initial);
        assert!(b.pin_status().is_none());
        assert_eq!(a.pin_status().unwrap().state, PinState::Ready);
        b.pin(true).await.unwrap();
        assert_eq!(sync.pins().unwrap().len(), 2);
    });
}

#[test]
fn nested_share_is_separate_and_a_removed_member_loses_the_pin() {
    let (srv, sync, space) = setup(EMAIL);
    block_on(async {
        put(&space, "/personal", b"one").await;
        put(&space, "/project/brief", b"two").await;
        sync.flush().await.unwrap();
        let inv = space
            .share(
                "/project",
                opts("lee@example.org", true, Delivery::SelfDelivered),
            )
            .await
            .unwrap();
        sync.flush().await.unwrap();
        let parent = space.pin("/", true).await.unwrap().unwrap();
        assert_eq!(parent.files, 1);
        assert_eq!(parent.skipped, 1);
        let nested = space.pin("/project", true).await.unwrap().unwrap();
        assert_eq!(nested.space, inv.space_id);
        assert_eq!(nested.files, 1);
        assert_eq!(sync.pins().unwrap().len(), 2);
        let (guest, shared) = join(&srv, &sync, &space, "alice@example.org");
        shared.pin("/", true).await.unwrap();
        assert!(!guest.pins().unwrap().is_empty());
        space
            .remove_member(guest.inner.ready_identity().unwrap().account_id())
            .await
            .unwrap();
        guest.flush().await.unwrap();
        assert!(guest.pins().unwrap().is_empty());
        assert_eq!(guest.pin_usage().0, 0);
        assert!(shared.pin("/", true).await.is_err());
    });
}

#[test]
fn offline_stream_keeps_large_events_and_a_catalogue_across_checkpoint_and_restart() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let bytes = data(6, 1_500_000);
        let log = space.stream("notes", 3).unwrap();
        let catalog = space.stream("catalog", 1).unwrap();
        catalog.append(b"schema").await.unwrap();
        for i in 0u8..19 {
            log.append(&[i; 5000]).await.unwrap();
        }
        log.append(&bytes).await.unwrap();
        let info = log.pin_with(std::slice::from_ref(&catalog)).await.unwrap();
        assert_eq!(info.events, 21);
        assert_eq!(info.state, PinState::Ready);
        assert!(sync.pin_usage().0 > bytes.len() as u64);
        sync.flush().await.unwrap();
        space.checkpoint_now().await.unwrap();
        log.append(b"tail").await.unwrap();
        sync.flush().await.unwrap();
        sync.refresh_pins().await.unwrap();
        assert_eq!(log.pin_status().unwrap().events, 22);
        assert_eq!(
            log.pin_status().unwrap().bytes,
            (1_500_000 + 19 * 5000 + 10) as u64
        );
        let usage = sync.pin_usage();
        catalog.pin(true).await.unwrap();
        assert_eq!(sync.pin_usage(), usage);
        assert!(sync.pins().unwrap().is_empty());
        assert_eq!(sync.stream_pins().unwrap().len(), 2);
        assert!(store.blob_list(BlobKind::Cache).await.unwrap().is_empty());
        let id = space.id();
        drop((space, sync, log, catalog));

        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        let sync = open(&srv, &store, LIMIT);
        let space = sync.space_by_id(id).await.unwrap();
        let log = space.stream("notes", 3).unwrap();
        let catalog = space.stream("catalog", 1).unwrap();
        assert_eq!(log.pin_status().unwrap().state, PinState::Ready);
        assert_eq!(
            catalog.reader().await.unwrap().read(0, 1).await.unwrap()[0].data,
            b"schema"
        );
        catalog.pin(false).await.unwrap();
        assert_eq!(sync.pin_usage(), usage);
        let events = log.reader().await.unwrap().read(0, 64).await.unwrap();
        assert_eq!(events.len(), 21);
        assert!(events[19].data == bytes);
        assert_eq!(events[20].data, b"tail");
        log.append(b"flight mode").await.unwrap();
        assert!(
            log.reader()
                .await
                .unwrap()
                .read(events[20].seq, 1)
                .await
                .unwrap()[0]
                .pending
        );
        sync.refresh_pins().await.unwrap();
        assert_eq!(log.pin_status().unwrap().events, 23);
        log.pin(false).await.unwrap();
        assert!(sync.stream_pins().unwrap().is_empty());
        assert!(held(&store).await.is_empty());
        assert_eq!(sync.pin_usage().0, 0);
    });
}

#[test]
fn interrupted_stream_refresh_preserves_previous_pin_and_other_selections() {
    let (srv, store, sync, space) = device(3 << 20);
    block_on(async {
        let log = space.stream("drafts", 1).unwrap();
        let other = sync.create_space("separate").await.unwrap();
        assert!(matches!(
            log.pin_with(&[other.stream("drafts", 1).unwrap()]).await,
            Err(Error::InvalidArgument(_))
        ));
        let file = put(&space, "/map", &data(34, 14_000)).await;
        log.append(&data(5, 1_100_000)).await.unwrap();
        sync.flush().await.unwrap();
        file.pin(true).await.unwrap();
        let files = held(&store).await;
        log.pin(true).await.unwrap();
        let original = held(&store).await;
        assert!(original.is_superset(&files) && files.len() < original.len());
        log.append(&data(7, 1_100_000)).await.unwrap();
        srv.set_break_after(|req| req.url.ends_with("/chunks/read"));
        sync.flush().await.unwrap();
        assert!(sync.refresh_pins().await.is_err());
        assert_eq!(log.pin_status().unwrap().state, PinState::Unavailable);
        assert_eq!(log.pin_status().unwrap().events, 1);
        assert_eq!(original, held(&store).await);
        srv.set_break_after(|_| false);
        store.commit_quota.set(true);
        assert!(sync.refresh_pins().await.is_err());
        store.commit_quota.set(false);
        assert_eq!(original, held(&store).await);
        sync.refresh_pins().await.unwrap();
        assert_eq!(log.pin_status().unwrap().events, 2);
        let complete = held(&store).await;
        log.append(&data(8, 1_100_000)).await.unwrap();
        sync.flush().await.unwrap();
        assert_eq!(log.pin_status().unwrap().state, PinState::TooLarge);
        assert_eq!(log.pin_status().unwrap().events, 2);
        assert_eq!(complete, held(&store).await);
        log.pin(false).await.unwrap();
        assert_eq!(files, held(&store).await);
        assert_eq!(file.pin_status().unwrap().state, PinState::Ready);
    });
}

/// Poll a bounded number of times, so a future that waits for a stalled
/// request fails the test instead of hanging it.
async fn promptly<T>(work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    for _ in 0..5_000 {
        if let Poll::Ready(value) = futures::poll!(&mut work) {
            return value;
        }
    }
    panic!("waited for a stalled download");
}

/// Drive `work` until `stop`, which a stalled request is expected to reach.
async fn until(work: &mut (impl Future + Unpin), stop: impl Fn() -> bool) {
    for _ in 0..5_000 {
        assert!(futures::poll!(&mut *work).is_pending());
        if stop() {
            return;
        }
    }
    panic!("never reached the stall");
}

/// Stall chunk reads from request `from` on, while the returned flag is set.
fn stall_reads(srv: &FakeServer, from: usize) -> (Rc<Cell<bool>>, Rc<Cell<bool>>) {
    let (on, reached) = (Rc::new(Cell::new(true)), Rc::new(Cell::new(false)));
    let (active, hit) = (on.clone(), reached.clone());
    let seen = RefCell::new(Vec::<Vec<u8>>::new());
    srv.set_stall(move |req| {
        if !active.get() || !req.url.ends_with("/chunks/read") {
            return false;
        }
        // A waiting request asks again on every poll.
        let mut seen = seen.borrow_mut();
        let n = seen.iter().position(|b| *b == req.body).unwrap_or_else(|| {
            seen.push(req.body.clone());
            seen.len() - 1
        });
        hit.set(hit.get() || n >= from);
        n >= from
    });
    (on, reached)
}

#[test]
fn unpin_stops_a_stalled_refresh_and_leaves_other_selections_alone() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let a = put(&space, "/a", &data(41, 60_000)).await;
        let b = put(&space, "/b", &data(42, 50_000)).await;
        let c = put(&space, "/c", &data(43, 40_000)).await;
        sync.flush().await.unwrap();
        a.pin(true).await.unwrap();
        b.pin(true).await.unwrap();
        a.write(PutSource::Bytes(data(44, 70_000)), PutOptions::default())
            .await
            .unwrap();
        let (on, reached) = stall_reads(&srv, 0);
        let mut flush = Box::pin(sync.flush());
        until(&mut flush, || reached.get()).await;
        // Local removals never wait for the network, related or not.
        promptly(b.pin(false)).await.unwrap();
        assert_eq!(a.pin_status().unwrap().state, PinState::Refreshing);
        promptly(a.pin(false)).await.unwrap();
        assert!(held(&store).await.is_empty());
        assert_eq!(sync.pin_usage().0, 0);
        // The refresh gives up on its own, without the request finishing.
        promptly(flush).await.unwrap();
        on.set(false);
        c.pin(true).await.unwrap();
        assert_eq!(sync.pins().unwrap().len(), 1);
    });
}

#[test]
fn a_stalled_download_does_not_block_another_selection() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let a = put(&space, "/a", &data(51, 60_000)).await;
        let b = put(&space, "/b", &data(52, 50_000)).await;
        sync.flush().await.unwrap();
        let (on, reached) = stall_reads(&srv, 0);
        let mut slow = Box::pin(a.pin(true));
        until(&mut slow, || reached.get()).await;
        on.set(false);
        promptly(b.pin(true)).await.unwrap();
        assert_eq!(b.pin_status().unwrap().state, PinState::Ready);
        on.set(true);
        let only_b = sync.pin_usage().0;
        // Removing a selection that is still being added cancels it.
        assert!(futures::poll!(&mut slow).is_pending());
        assert!(promptly(a.pin(false)).await.unwrap().is_none());
        assert!(matches!(promptly(slow).await, Err(Error::PinCancelled)));
        assert!(a.pin_status().is_none());
        assert_eq!(sync.pin_usage().0, only_b);
        b.pin(false).await.unwrap();
        assert!(held(&store).await.is_empty());
    });
}

#[test]
fn a_dropped_download_is_swept_without_harming_committed_pins() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let a = put(&space, "/a", &data(61, 9_000)).await;
        let b = put(&space, "/b", &data(62, 1_500_000)).await;
        sync.flush().await.unwrap();
        a.pin(true).await.unwrap();
        let committed = held(&store).await;
        let (on, reached) = stall_reads(&srv, 1);
        {
            let mut slow = Box::pin(b.pin(true));
            until(&mut slow, || reached.get()).await;
            assert!(held(&store).await.len() > committed.len());
        }
        on.set(false);
        promptly(sync.refresh_pins()).await.unwrap();
        assert_eq!(held(&store).await, committed);
        assert_eq!(a.pin_status().unwrap().state, PinState::Ready);
        b.pin(true).await.unwrap();
        assert_eq!(sync.pins().unwrap().len(), 2);
    });
}

#[test]
fn a_running_download_keeps_shared_bytes_of_a_removed_pin() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let shared = data(71, 90_000);
        let first = put(&space, "/trip/a", &shared).await;
        let other = data(72, 80_000);
        put(&space, "/trip/b", &other).await;
        sync.flush().await.unwrap();
        first.pin(true).await.unwrap();
        let (on, reached) = stall_reads(&srv, 0);
        let mut folder = Box::pin(space.pin("/trip", true));
        until(&mut folder, || reached.get()).await;
        promptly(first.pin(false)).await.unwrap();
        on.set(false);
        assert_eq!(folder.await.unwrap().unwrap().files, 2);
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        for (path, bytes) in [("/trip/a", &shared), ("/trip/b", &other)] {
            let node = space.node(path).await.unwrap().unwrap();
            assert_eq!(&node.read_all().await.unwrap(), bytes);
        }
        space.pin("/trip", false).await.unwrap();
        assert!(held(&store).await.is_empty());
    });
}

#[test]
fn concurrent_downloads_cannot_exceed_the_shared_budget() {
    let (srv, store, sync, space) = device(160 << 10);
    block_on(async {
        let a = put(&space, "/a", &data(81, 90_000)).await;
        let b = put(&space, "/b", &data(82, 90_000)).await;
        sync.flush().await.unwrap();
        let (on, reached) = stall_reads(&srv, 0);
        let mut slow = Box::pin(a.pin(true));
        until(&mut slow, || reached.get()).await;
        on.set(false);
        b.pin(true).await.unwrap();
        let committed = held(&store).await;
        assert!(matches!(slow.await, Err(Error::InvalidArgument(_))));
        assert_eq!(held(&store).await, committed);
        let (used, limit) = sync.pin_usage();
        assert!(used <= limit);
        assert_eq!(b.pin_status().unwrap().state, PinState::Ready);
        assert!(a.pin_status().is_none());
    });
}

type Delivered = Rc<RefCell<Vec<ChunkId>>>;

/// Fail chunk reads while `fail` says so. Returns the number of reads and
/// every container that was delivered, in order.
fn watch_reads(
    srv: &FakeServer,
    fail: impl Fn(usize) -> bool + 'static,
) -> (Rc<Cell<usize>>, Delivered) {
    let reads = Rc::new(Cell::new(0));
    let delivered = Rc::new(RefCell::new(Vec::new()));
    let (n, ids) = (reads.clone(), delivered.clone());
    srv.set_break_after(move |req| {
        if !req.url.ends_with("/chunks/read") {
            return false;
        }
        n.set(n.get() + 1);
        if fail(n.get()) {
            return true;
        }
        let req: fsync_proto::api::ReadRequest = serde_json::from_slice(&req.body).unwrap();
        ids.borrow_mut()
            .extend(req.chunks.iter().map(|c| c.chunk_id));
        false
    });
    (reads, delivered)
}

fn stored(ids: &RefCell<Vec<ChunkId>>) -> BTreeSet<[u8; 32]> {
    ids.borrow().iter().map(|id| id.0).collect()
}

#[test]
fn an_oversized_folder_reads_no_content_and_waits_for_a_change() {
    let (srv, store, sync, space) = device(200 << 10);
    block_on(async {
        put(&space, "/trip/a", &data(91, 20_000)).await;
        sync.flush().await.unwrap();
        space.pin("/trip", true).await.unwrap();
        let committed = held(&store).await;
        let (reads, _) = watch_reads(&srv, |_| false);
        for (path, seed) in [("/trip/b", 92), ("/trip/c", 93), ("/trip/d", 94)] {
            put(&space, path, &data(seed, 80_000)).await;
        }
        sync.flush().await.unwrap();
        assert_eq!(sync.pins().unwrap()[0].state, PinState::TooLarge);
        for _ in 0..2 {
            assert!(matches!(
                sync.refresh_pins().await,
                Err(Error::InvalidArgument(_))
            ));
        }
        assert_eq!(reads.get(), 0);
        assert_eq!(held(&store).await, committed);
        // A change that makes it fit is picked up without a forced refresh.
        space
            .node("/trip/d")
            .await
            .unwrap()
            .unwrap()
            .delete()
            .await
            .unwrap();
        sync.flush().await.unwrap();
        assert_eq!(sync.pins().unwrap()[0].state, PinState::Ready);
        assert_eq!(sync.pins().unwrap()[0].files, 3);
    });
}

#[test]
fn preflight_counts_other_selections_and_removing_one_allows_a_retry() {
    let (srv, _store, sync, space) = device(200 << 10);
    block_on(async {
        let other = put(&space, "/other", &data(101, 90_000)).await;
        put(&space, "/trip/a", &data(102, 9_000)).await;
        sync.flush().await.unwrap();
        other.pin(true).await.unwrap();
        space.pin("/trip", true).await.unwrap();
        let (reads, delivered) = watch_reads(&srv, |_| false);
        put(&space, "/trip/b", &data(103, 60_000)).await;
        put(&space, "/trip/c", &data(104, 60_000)).await;
        sync.flush().await.unwrap();
        let trip = space.node("/trip").await.unwrap().unwrap();
        assert_eq!(trip.pin_status().unwrap().state, PinState::TooLarge);
        // Only the two manifests, and nothing at all until something changes.
        assert!(reads.get() <= 2);
        assert!(delivered.borrow().len() <= 2);
        // The other selection may still have released an old page.
        let _ = refresh(&sync.inner, false).await;
        let before = reads.get();
        srv.clock.advance(24 * 3_600_000);
        refresh(&sync.inner, false).await.unwrap();
        assert_eq!(reads.get(), before);
        other.pin(false).await.unwrap();
        refresh(&sync.inner, false).await.unwrap();
        assert_eq!(trip.pin_status().unwrap().state, PinState::Ready);
    });
}

#[test]
fn a_failed_refresh_resumes_from_its_verified_containers_and_backs_off() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        put(&space, "/trip/a", &data(111, 9_000)).await;
        sync.flush().await.unwrap();
        space.pin("/trip", true).await.unwrap();
        let committed = held(&store).await;
        let mut all = Vec::new();
        for (path, seed) in [("/trip/b", 112), ("/trip/c", 113), ("/trip/d", 114)] {
            let bytes = data(seed, 90_000);
            put(&space, path, &bytes).await;
            all.push((path, bytes));
        }
        // Three manifests and one file arrive before the connection fails.
        let limit = Rc::new(Cell::new(4));
        let allowed = limit.clone();
        let (reads, delivered) = watch_reads(&srv, move |n| n > allowed.get());
        sync.flush().await.unwrap();
        let state = || sync.pins().unwrap()[0].state;
        assert_eq!(state(), PinState::Unavailable);
        assert_eq!(sync.pins().unwrap()[0].files, 1);
        assert_eq!(delivered.borrow().len(), 4);
        assert!(held(&store).await.is_superset(&stored(&delivered)));
        assert!(held(&store).await.is_superset(&committed));

        // A wakeup without any change waits. A later tick tries again.
        let before = reads.get();
        refresh(&sync.inner, false).await.unwrap();
        assert_eq!(reads.get(), before);
        srv.clock.advance(60_000);
        limit.set(before + 1);
        assert!(refresh(&sync.inner, false).await.is_err());
        assert_eq!(delivered.borrow().len(), 5);
        limit.set(usize::MAX);
        sync.refresh_pins().await.unwrap();
        assert_eq!(state(), PinState::Ready);
        // Every container crossed the network once.
        assert_eq!(delivered.borrow().len(), stored(&delivered).len());
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        for (path, bytes) in &all {
            let node = space.node(path).await.unwrap().unwrap();
            assert_eq!(&node.read_all().await.unwrap(), bytes);
        }
        space.pin("/trip", false).await.unwrap();
        assert!(held(&store).await.is_empty());
    });
}

#[test]
fn an_incomplete_refresh_is_released_on_unpin_and_swept_on_restart() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        for path in ["/one", "/two"] {
            put(
                &space,
                &format!("{path}/a"),
                &data(path.as_bytes()[1], 9_000),
            )
            .await;
        }
        sync.flush().await.unwrap();
        space.pin("/one", true).await.unwrap();
        space.pin("/two", true).await.unwrap();
        let committed = held(&store).await;
        let allowed = Rc::new(Cell::new(true));
        let odd = allowed.clone();
        // Each selection gets its manifest and loses the content twice.
        let (_, _) = watch_reads(&srv, move |n| odd.get() && n % 3 != 1);
        put(&space, "/one/b", &data(121, 1_500_000)).await;
        sync.flush().await.unwrap();
        let one = held(&store).await;
        assert!(one.len() > committed.len());
        space.pin("/one", false).await.unwrap();
        assert!(held(&store).await.is_subset(&committed));
        put(&space, "/two/b", &data(122, 1_500_000)).await;
        sync.flush().await.unwrap();
        let left = held(&store).await;
        assert!(!left.is_subset(&committed));
        allowed.set(false);
        drop((space, sync));
        let sync = open(&srv, &store, LIMIT);
        assert!(held(&store).await.is_subset(&committed));
        sync.refresh_pins().await.unwrap();
        assert_eq!(sync.pins().unwrap()[0].files, 2);
    });
}

#[test]
fn a_failed_stream_refresh_keeps_complete_large_events() {
    let (srv, _store, sync, space) = device(LIMIT);
    block_on(async {
        let log = space.stream("notes", 1).unwrap();
        log.append(b"first").await.unwrap();
        sync.flush().await.unwrap();
        log.pin(true).await.unwrap();
        for seed in [131, 132] {
            log.append(&data(seed, 1_100_000)).await.unwrap();
        }
        let broken = Rc::new(Cell::new(true));
        let fail = broken.clone();
        let (_, delivered) = watch_reads(&srv, move |n| fail.get() && n > 1);
        sync.flush().await.unwrap();
        assert_eq!(log.pin_status().unwrap().state, PinState::Unavailable);
        assert!(!delivered.borrow().is_empty());
        broken.set(false);
        sync.refresh_pins().await.unwrap();
        assert_eq!(log.pin_status().unwrap().events, 3);
        assert_eq!(delivered.borrow().len(), stored(&delivered).len());
        // Removing a stream also interrupts a refresh of it.
        log.append(&data(133, 1_100_000)).await.unwrap();
        let (_, reached) = stall_reads(&srv, 0);
        let mut flush = Box::pin(sync.flush());
        until(&mut flush, || reached.get()).await;
        assert!(promptly(log.pin(false)).await.unwrap().is_none());
        promptly(flush).await.unwrap();
        assert_eq!(sync.pin_usage().0, 0);
    });
}

#[test]
fn a_lost_request_does_not_fail_a_first_save() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let bytes = data(141, 20_000_000);
        let file = put(&space, "/movie", &bytes).await;
        sync.flush().await.unwrap();
        // Every other request after the manifest is lost.
        let (reads, delivered) = watch_reads(&srv, |n| n % 2 == 0);
        file.pin(true).await.unwrap();
        assert!(reads.get() > 4);
        assert_eq!(delivered.borrow().len(), stored(&delivered).len());
        assert!(held(&store).await.is_superset(&stored(&delivered)));
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        assert_eq!(file.read_all().await.unwrap(), bytes);
    });
}

#[test]
fn an_interrupted_first_save_continues_and_can_be_cancelled() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        for (path, seed) in [("/trip/a", 151), ("/trip/b", 152), ("/trip/c", 153)] {
            put(&space, path, &data(seed, 90_000)).await;
        }
        sync.flush().await.unwrap();
        let trip = space.node("/trip").await.unwrap().unwrap();
        // Three manifests and one file arrive before the connection fails.
        let limit = Rc::new(Cell::new(4));
        let allowed = limit.clone();
        let (reads, delivered) = watch_reads(&srv, move |n| n > allowed.get());
        assert!(matches!(trip.pin(true).await, Err(Error::Offline)));
        assert!(trip.pin_status().is_none());
        assert!(sync.pins().unwrap().is_empty());
        assert_eq!(delivered.borrow().len(), 4);
        assert!(held(&store).await.is_superset(&stored(&delivered)));
        // Neither an ordinary sync nor another failure drops them.
        sync.flush().await.unwrap();
        limit.set(reads.get() + 1);
        assert!(trip.pin(true).await.is_err());
        assert_eq!(delivered.borrow().len(), 5);
        limit.set(usize::MAX);
        assert_eq!(trip.pin(true).await.unwrap().unwrap().files, 3);
        assert_eq!(delivered.borrow().len(), 6);
        assert_eq!(delivered.borrow().len(), stored(&delivered).len());
        trip.pin(false).await.unwrap();
        assert!(held(&store).await.is_empty());

        // The person changes their mind instead of trying again.
        let start = reads.get();
        limit.set(start + 4);
        assert!(trip.pin(true).await.is_err());
        assert!(!held(&store).await.is_empty());
        assert!(trip.pin(false).await.unwrap().is_none());
        assert!(held(&store).await.is_empty());

        // Or never comes back.
        limit.set(reads.get() + 4);
        assert!(trip.pin(true).await.is_err());
        srv.clock.advance(59 * 60_000);
        refresh(&sync.inner, false).await.unwrap();
        assert!(!held(&store).await.is_empty());
        srv.clock.advance(60_000);
        refresh(&sync.inner, false).await.unwrap();
        assert!(held(&store).await.is_empty());

        // A restart has nothing that remembers the attempt.
        limit.set(reads.get() + 4);
        assert!(trip.pin(true).await.is_err());
        assert!(!held(&store).await.is_empty());
        drop((trip, space, sync));
        let _sync = open(&srv, &store, LIMIT);
        assert!(held(&store).await.is_empty());
    });
}

#[test]
fn an_interrupted_first_save_yields_to_a_write_on_a_full_disk() {
    let (srv, store, sync, space) = device(LIMIT);
    block_on(async {
        let a = put(&space, "/a", &data(161, 9_000)).await;
        let b = put(&space, "/b", &data(162, 6_000_000)).await;
        sync.flush().await.unwrap();
        a.pin(true).await.unwrap();
        let committed = held(&store).await;
        // The manifest and the first group arrive.
        let (_, _) = watch_reads(&srv, |n| n > 2);
        assert!(b.pin(true).await.is_err());
        assert!(held(&store).await.len() > committed.len() + 1);
        store.capacity.set(Some(store.inner.blob_bytes()));
        let _ = space.mkdir("/first").await;
        refresh(&sync.inner, false).await.unwrap();
        assert_eq!(held(&store).await, committed);
        space.mkdir("/second").await.unwrap();
        assert!(a.pin_status().is_some());
        assert_eq!(held(&store).await, committed);
    });
}

/// A replica whose storage holds only its blobs and `spare` bytes more.
fn full(store: &CountingStore, spare: u64) {
    store.capacity.set(Some(store.inner.blob_bytes() + spare));
}

// This device knows the checkpoint but must fetch the tree before it
// can list or save the folder. Fill all remaining space, as on first use
// of a connected laptop whose downloads have filled the disk.
async fn cold_folder(disposable: usize) -> (FakeServer, CountingStore, Sync, Space) {
    let (srv, store, sync, space) = device(LIMIT);
    let id = space.id();
    put(&space, "/trip/note", b"gate 11").await;
    sync.flush().await.unwrap();
    space.checkpoint_now().await.unwrap();
    // The base manifest is durable metadata, unlike the pages it names.
    let root = space.cell().unwrap().rec().tree_base.unwrap().cp_id.0;
    drop((space, sync));
    for page in store.blob_list(BlobKind::Page).await.unwrap() {
        if page != root {
            store.blob_delete(BlobKind::Page, &page).await.unwrap();
        }
    }
    assert_eq!(store.blob_list(BlobKind::Page).await.unwrap(), [root]);
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new(EMAIL));
    let mut cfg = config("laptop");
    cfg.policy.pin_limit_bytes = LIMIT;
    let sync = Sync::open(cfg, host).await.unwrap();
    let space = sync.space_by_id(id).await.unwrap();
    assert!(store.blob_list(BlobKind::Cache).await.unwrap().is_empty());
    if disposable > 0 {
        crate::objects::cache::put(&sync.inner, &[42; 32], &data(176, disposable))
            .await
            .unwrap();
    }
    full(&store, 0);
    (srv, store, sync, space)
}

#[test]
fn a_cold_folder_can_be_listed_without_any_room_for_cache() {
    block_on(async {
        let (_srv, store, _sync, space) = cold_folder(0).await;
        assert_eq!(space.list("/trip").await.unwrap().len(), 1);
        assert!(store.blob_list(BlobKind::Cache).await.unwrap().is_empty());
    });
}

#[test]
fn saving_a_cold_folder_reclaims_room_for_its_tree() {
    block_on(async {
        let (srv, store, sync, space) = cold_folder(1 << 20).await;
        let pin = space.pin("/trip", true).await.unwrap().unwrap();
        assert_eq!(pin.state, PinState::Ready);
        assert_eq!(pin.files, 1);
        let id = space.id();
        drop((space, sync));
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        let sync = open(&srv, &store, LIMIT);
        let space = sync.space_by_id(id).await.unwrap();
        assert_eq!(space.list("/trip").await.unwrap().len(), 1);
        assert_eq!(
            space
                .node("/trip/note")
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"gate 11"
        );
    });
}

#[test]
fn a_save_takes_room_from_the_cache_but_not_from_other_copies() {
    let (srv, store, sync, space) = device(LIMIT);
    let id = space.id();
    drop((space, sync));
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new(EMAIL));
    let mut cfg = config("laptop");
    cfg.policy.pin_limit_bytes = LIMIT;
    let sync = block_on(Sync::open(cfg, host)).unwrap();
    let space = block_on(sync.space_by_id(id)).unwrap();
    block_on(async {
        let a = put(&space, "/a", &data(171, 50_000)).await;
        let b = put(&space, "/b", &data(172, 3_000_000)).await;
        let c = put(&space, "/c", &data(173, 3_000_000)).await;
        sync.flush().await.unwrap();
        a.pin(true).await.unwrap();
        assert!(sync.inner.cache_lru.borrow().total() > 6_000_000);
        full(&store, 0);
        b.pin(true).await.unwrap();
        assert_eq!(b.pin_status().unwrap().state, PinState::Ready);
        // Nothing disposable is left for the next one.
        let limit = store.inner.blob_bytes();
        let cached = sync.inner.cache_lru.borrow().total();
        store.capacity.set(Some(limit - cached));
        let kept = held(&store).await;
        assert!(matches!(
            c.pin(true).await,
            Err(Error::Store(StoreError::QuotaExceeded))
        ));
        assert_eq!(held(&store).await, kept);
        for node in [&a, &b] {
            assert_eq!(node.pin_status().unwrap().state, PinState::Ready);
        }
        assert!(c.pin_status().is_none());
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        assert_eq!(b.read_all().await.unwrap(), data(172, 3_000_000));
    });
}
