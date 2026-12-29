//! Damaged local copies of downloaded containers against the fake instance.
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use fsync_proto::api::ReadRequest;
use pollster::block_on;

use super::cache;
use super::tests::data;
use crate::testing::fake::FakeServer;
use crate::testing::flows::{server, signed_up};
use crate::testing::{CountingStore, TestIdTokens, config};
use crate::{
    BlobKind, ChunkId, Error, Host, LocalStore, Node, PinState, PutOptions, PutSource, Space, Sync,
};

const EMAIL: &str = "dana@example.org";

fn open(srv: &FakeServer, store: &CountingStore, cache_bytes: u64) -> Sync {
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new(EMAIL));
    let mut cfg = config("laptop");
    cfg.policy.cache_limit_bytes = cache_bytes;
    block_on(Sync::open(cfg, host)).unwrap()
}

fn device(cache_bytes: u64) -> (FakeServer, CountingStore, Sync, Space) {
    let srv = server();
    let store = CountingStore::default();
    let sync = open(&srv, &store, cache_bytes);
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    (srv, store, sync, space)
}

async fn put(s: &Space, path: &str, bytes: &[u8]) -> Node {
    let source = PutSource::Bytes(bytes.to_vec());
    s.put(path, source, PutOptions::default()).await.unwrap()
}

/// Flip one byte of a stored blob, as a failing disk might.
async fn damage(store: &CountingStore, kind: BlobKind, id: &[u8; 32]) {
    let mut bytes = store.blob_get(kind, id).await.unwrap().unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    store.blob_delete(kind, id).await.unwrap();
    store.blob_put(kind, id, &bytes).await.unwrap();
}

async fn damage_all(store: &CountingStore, kind: BlobKind) -> usize {
    let ids = store.blob_list(kind).await.unwrap();
    for id in &ids {
        damage(store, kind, id).await;
    }
    ids.len()
}

async fn intact(store: &CountingStore, kind: BlobKind) -> bool {
    for id in store.blob_list(kind).await.unwrap() {
        let bytes = store.blob_get(kind, &id).await.unwrap().unwrap();
        if fsync_chunk::chunk_id(&bytes).0 != id {
            return false;
        }
    }
    true
}

/// Every container requested from the server from now on.
fn requested(srv: &FakeServer) -> Rc<RefCell<Vec<ChunkId>>> {
    let ids = Rc::new(RefCell::new(Vec::new()));
    let seen = ids.clone();
    srv.set_intercept(move |req| {
        if req.url.ends_with("/chunks/read") {
            let req: ReadRequest = serde_json::from_slice(&req.body).unwrap();
            seen.borrow_mut()
                .extend(req.chunks.iter().map(|c| c.chunk_id));
        }
        None
    });
    ids
}

#[test]
fn damaged_cache_entries_are_fetched_again_once() {
    let (srv, store, sync, space) = device(64 << 20);
    block_on(async {
        let bytes = data(1, 3_000_000);
        let file = put(&space, "/movie", &bytes).await;
        sync.flush().await.unwrap();
        assert_eq!(file.read_all().await.unwrap(), bytes);
        // The manifest and every data chunk.
        assert!(damage_all(&store, BlobKind::Cache).await > 1);
        let ids = requested(&srv);
        assert_eq!(file.read_all().await.unwrap(), bytes);
        assert!(!ids.borrow().is_empty());
        assert!(intact(&store, BlobKind::Cache).await);
        ids.borrow_mut().clear();
        assert_eq!(file.read_all().await.unwrap(), bytes);
        assert!(ids.borrow().is_empty());

        // A small range repairs just the chunk it touches.
        damage_all(&store, BlobKind::Cache).await;
        let part = file.read(Some((1_000_000, 1_000_100)));
        let mut part = part.interactive();
        assert_eq!(
            part.read_to_end().await.unwrap(),
            bytes[1_000_000..1_000_100]
        );
        assert_eq!(ids.borrow().len(), 2);

        // Nothing is kept or served if the replacement is not authentic.
        damage_all(&store, BlobKind::Cache).await;
        srv.set_tamper(|req, resp| {
            if req.url.ends_with("/chunks/read") {
                let last = resp.body.len() - 1;
                resp.body[last] ^= 1;
            }
        });
        assert!(matches!(file.read_all().await, Err(Error::Protocol(_))));
        srv.clear_tamper();
        assert_eq!(file.read_all().await.unwrap(), bytes);
    });
}

#[test]
fn damaged_metadata_is_repaired_after_a_restart() {
    let (srv, store, sync, space) = device(64 << 20);
    block_on(async {
        for i in 0..40 {
            put(&space, &format!("/docs/{i}"), &[i; 200]).await;
        }
        sync.flush().await.unwrap();
        space.checkpoint_now().await.unwrap();
        // Read the tree from cached pages instead of the locally built ones.
        let id = space.id();
        drop((space, sync));
        for page in store.blob_list(BlobKind::Page).await.unwrap() {
            store.blob_delete(BlobKind::Page, &page).await.unwrap();
        }
        let warm = open(&srv, &store, 64 << 20);
        let space = warm.space_by_id(id).await.unwrap();
        assert_eq!(space.list("/docs").await.unwrap().len(), 40);
        drop((space, warm));
        assert!(damage_all(&store, BlobKind::Cache).await > 0);
        let again = open(&srv, &store, 64 << 20);
        let space = again.space_by_id(id).await.unwrap();
        assert_eq!(space.list("/docs").await.unwrap().len(), 40);
        for i in 0..40 {
            let node = space.node(&format!("/docs/{i}")).await.unwrap().unwrap();
            assert_eq!(node.read_all().await.unwrap(), [i; 200]);
        }
        assert!(intact(&store, BlobKind::Cache).await);
    });
}

#[test]
fn damaged_pins_are_repaired_by_a_read_and_stored_by_a_refresh() {
    let (srv, store, sync, space) = device(0);
    block_on(async {
        let bytes = data(3, 3_000_000);
        let file = put(&space, "/map", &bytes).await;
        let other = put(&space, "/other", &data(4, 9_000)).await;
        sync.flush().await.unwrap();
        file.pin(true).await.unwrap();
        other.pin(true).await.unwrap();
        let ids: Vec<_> = store.blob_list(BlobKind::Pinned).await.unwrap();
        let mut largest = (0, [0; 32]);
        for id in &ids {
            let n = store.blob_get(BlobKind::Pinned, id).await.unwrap().unwrap();
            largest = largest.max((n.len(), *id));
        }
        let chunk = largest.1;

        // Offline, the copy is gone and the selection says so.
        damage(&store, BlobKind::Pinned, &chunk).await;
        srv.set_break_after(|req| req.url.ends_with("/chunks/read"));
        assert!(matches!(file.read_all().await, Err(Error::Offline)));
        assert_eq!(file.pin_status().unwrap().state, PinState::Unavailable);
        assert_eq!(other.pin_status().unwrap().state, PinState::Ready);
        srv.set_break_after(|_| false);
        let read = requested(&srv);
        sync.refresh_pins().await.unwrap();
        // Everything else was still there.
        assert_eq!(*read.borrow(), [ChunkId(chunk)]);
        assert_eq!(file.pin_status().unwrap().state, PinState::Ready);

        // Online, the same read succeeds, with and without helper threads.
        for helpers in [false, true] {
            damage(&store, BlobKind::Pinned, &chunk).await;
            let mut stream = file.read(None);
            if helpers {
                stream.verify_with(Decline).await.unwrap();
            }
            assert_eq!(stream.read_to_end().await.unwrap(), bytes);
            assert_eq!(file.pin_status().unwrap().state, PinState::Unavailable);
            sync.refresh_pins().await.unwrap();
            assert!(intact(&store, BlobKind::Pinned).await);
        }
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        assert_eq!(file.read_all().await.unwrap(), bytes);
    });
}

/// Leaves every chunk to the client.
struct Decline;

impl crate::ChunkVerifier for Decline {
    fn verify<'a>(
        &'a self,
        _: &'a fsync_chunk::ChunkRef,
        _: &'a [u8],
    ) -> crate::LocalFuture<'a, Option<Vec<u8>>> {
        Box::pin(std::future::ready(None))
    }
}

#[test]
fn pending_writes_survive_damage_and_replace_a_bad_cached_copy() {
    let (srv, store, sync, space) = device(64 << 20);
    block_on(async {
        let bytes = data(5, 1_500_000);
        let file = put(&space, "/draft", &bytes).await;
        let pending = store.blob_list(BlobKind::Pending).await.unwrap();
        srv.set_intercept(|req| panic!("network for a pending file: {:?}", req.url));
        for id in &pending {
            cache::put(&sync.inner, id, b"damaged").await.unwrap();
        }
        assert_eq!(file.read_all().await.unwrap(), bytes);
        assert!(intact(&store, BlobKind::Cache).await);

        // Keep even a damaged upload. It is the only copy there is.
        damage_all(&store, BlobKind::Pending).await;
        for id in store.blob_list(BlobKind::Cache).await.unwrap() {
            store.blob_delete(BlobKind::Cache, &id).await.unwrap();
        }
        assert!(matches!(file.read_all().await, Err(Error::Protocol(_))));
        let mut left = store.blob_list(BlobKind::Pending).await.unwrap();
        let mut pending = pending;
        left.sort_unstable();
        pending.sort_unstable();
        assert_eq!(left, pending);
    });
}

#[test]
fn a_cancelled_repair_keeps_the_index_and_a_late_one_spares_a_good_copy() {
    let (_srv, store, sync, space) = device(64 << 20);
    block_on(async {
        let file = put(&space, "/note", &data(6, 50_000)).await;
        sync.flush().await.unwrap();
        let expected = file.read_all().await.unwrap();
        damage_all(&store, BlobKind::Cache).await;
        let total = sync.inner.cache_lru.borrow().total();
        store.stall_cache_delete.set(true);
        {
            let mut read = std::pin::pin!(file.read_all());
            let polls = Cell::new(0);
            while polls.get() < 50 {
                assert!(futures::poll!(&mut read).is_pending());
                polls.set(polls.get() + 1);
            }
        }
        assert_eq!(sync.inner.cache_lru.borrow().total(), total);
        store.stall_cache_delete.set(false);
        assert_eq!(file.read_all().await.unwrap(), expected);
        assert_eq!(sync.inner.cache_lru.borrow().total(), total);

        // A second reader can still hold the bytes from before the repair.
        let ids = store.blob_list(BlobKind::Cache).await.unwrap();
        for id in &ids {
            cache::discard_damaged(&sync.inner, id).await.unwrap();
        }
        assert_eq!(store.blob_list(BlobKind::Cache).await.unwrap(), ids);
        assert!(intact(&store, BlobKind::Cache).await);
    });
}

fn fail(store: &CountingStore, kind: BlobKind, id: &[u8; 32]) {
    store.unreadable.borrow_mut().insert((kind, *id));
}

async fn fail_all(store: &CountingStore, kind: BlobKind) -> usize {
    let ids = store.blob_list(kind).await.unwrap();
    for id in &ids {
        fail(store, kind, id);
    }
    ids.len()
}

#[test]
fn unreadable_cache_entries_are_replaced() {
    let (srv, store, sync, space) = device(64 << 20);
    block_on(async {
        let bytes = data(7, 3_000_000);
        let file = put(&space, "/movie", &bytes).await;
        sync.flush().await.unwrap();
        assert_eq!(file.read_all().await.unwrap(), bytes);
        assert!(fail_all(&store, BlobKind::Cache).await > 1);
        assert_eq!(file.read_all().await.unwrap(), bytes);
        assert!(store.unreadable.borrow().is_empty());
        let ids = requested(&srv);
        assert_eq!(file.read_all().await.unwrap(), bytes);
        assert!(ids.borrow().is_empty());

        // Offline this is a missing file, not a broken store.
        fail_all(&store, BlobKind::Cache).await;
        srv.set_break_after(|req| req.url.ends_with("/chunks/read"));
        assert!(matches!(file.read_all().await, Err(Error::Offline)));
        srv.set_break_after(|_| false);
        assert_eq!(file.read_all().await.unwrap(), bytes);
    });
}

#[test]
fn an_unreadable_pin_is_kept_until_its_replacement_arrives() {
    let (srv, store, sync, space) = device(0);
    block_on(async {
        let bytes = data(8, 60_000);
        let file = put(&space, "/map", &bytes).await;
        sync.flush().await.unwrap();
        file.pin(true).await.unwrap();
        let ids = store.blob_list(BlobKind::Pinned).await.unwrap();
        let root = file.read_all().await.unwrap();
        assert_eq!(root, bytes);
        fail_all(&store, BlobKind::Pinned).await;
        srv.set_break_after(|req| req.url.ends_with("/chunks/read"));
        assert!(matches!(file.read_all().await, Err(Error::Offline)));
        assert_eq!(file.pin_status().unwrap().state, PinState::Unavailable);
        assert!(sync.refresh_pins().await.is_err());
        // The device may only have failed for a moment.
        assert_eq!(store.blob_list(BlobKind::Pinned).await.unwrap(), ids);

        srv.set_break_after(|_| false);
        assert_eq!(file.read_all().await.unwrap(), bytes);
        sync.refresh_pins().await.unwrap();
        assert_eq!(file.pin_status().unwrap().state, PinState::Ready);
        srv.set_intercept(|req| panic!("network while offline: {:?}", req.url));
        assert_eq!(file.read_all().await.unwrap(), bytes);
        file.pin(false).await.unwrap();
        assert!(store.blob_list(BlobKind::Pinned).await.unwrap().is_empty());
    });
}

#[test]
fn damaged_checkpoint_pages_are_replaced_after_a_restart() {
    let (srv, store, sync, space) = device(64 << 20);
    block_on(async {
        for i in 0..40 {
            put(&space, &format!("/docs/{i}"), &[i; 200]).await;
        }
        sync.flush().await.unwrap();
        space.checkpoint_now().await.unwrap();
        let id = space.id();
        drop((space, sync));
        let entries = srv.log_len(&id);
        let mut pages = store.blob_list(BlobKind::Page).await.unwrap();
        pages.sort_unstable();
        assert!(!pages.is_empty());
        for unreadable in [false, true] {
            if unreadable {
                fail_all(&store, BlobKind::Page).await;
            } else {
                damage_all(&store, BlobKind::Page).await;
            }
            // Keep them while nothing can take their place.
            srv.set_break_after(|req| req.url.ends_with("/chunks/read"));
            let offline = open(&srv, &store, 0);
            let space = offline.space_by_id(id).await.unwrap();
            assert!(matches!(space.list("/docs").await, Err(Error::Offline)));
            drop((space, offline));
            let mut left = store.blob_list(BlobKind::Page).await.unwrap();
            left.sort_unstable();
            assert_eq!(left, pages);

            srv.set_break_after(|_| false);
            let online = open(&srv, &store, 0);
            let space = online.space_by_id(id).await.unwrap();
            assert_eq!(space.list("/docs").await.unwrap().len(), 40);
            for i in 0..40 {
                assert!(space.node(&format!("/docs/{i}")).await.unwrap().is_some());
            }
            online.flush().await.unwrap();
            drop((space, online));
            assert!(intact(&store, BlobKind::Page).await);

            // The replacements serve a cold start without a connection.
            srv.set_break_after(|req| req.url.ends_with("/chunks/read"));
            let again = open(&srv, &store, 0);
            let space = again.space_by_id(id).await.unwrap();
            assert_eq!(space.list("/docs").await.unwrap().len(), 40);
            srv.set_break_after(|_| false);
        }
        // Nobody objected to a good checkpoint over a bad disk.
        assert_eq!(srv.log_len(&id), entries);
    });
}
