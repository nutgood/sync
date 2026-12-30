//! Objects against the fake server (client.md C-10, C-11, C-18.6, C-18.7).

use pollster::block_on;

use crate::error::Error;
use crate::events::Event;
use crate::meta::MetaValue;
use crate::store::memory::MemoryStore;
use crate::testing::flows::{open, server, signed_up};
use crate::{ByteSource, HostError, NodeKind, PutOptions, PutSource, Space, Sync, VersionKind};

/// A pseudo-random payload (BLAKE3 XOF of a seed), so chunking cuts somewhere.
pub(crate) fn data(seed: u8, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    fsync_crypto::hash::kdf_xof(&[seed; 32], "fsync chunk v1", &[b"test"], &mut v);
    v
}

pub(crate) fn setup(email: &str) -> (crate::testing::fake::FakeServer, Sync, Space) {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    (srv, a, s)
}

fn put(s: &Space, path: &str, bytes: Vec<u8>) -> crate::Node {
    block_on(s.put(path, PutSource::Bytes(bytes), PutOptions::default())).unwrap()
}

#[test]
fn version_lookup_does_not_walk_the_file_history() {
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("revisions@example.org"));
    let sync = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    let other = put(&space, "/other", vec![0]);
    let node = put(&space, "/note", vec![1]);
    for value in 2..=16 {
        put(&space, "/note", vec![value]);
    }
    block_on(sync.flush()).unwrap();
    put(&space, "/note", vec![17]);
    let versions = block_on(node.versions()).unwrap();
    assert_eq!(versions.len(), 17);
    assert!(store.version_scans.get() > 0);
    store.version_scans.set(0);
    for (i, version) in versions.iter().rev().enumerate() {
        let view = block_on(node.at(version.id)).unwrap();
        assert_eq!(&view.info, version);
        assert_eq!(block_on(view.read_all()).unwrap(), [i as u8 + 1]);
    }
    assert_eq!(store.version_scans.get(), 0);
    assert!(matches!(
        block_on(other.at(versions[0].id)),
        Err(Error::NotFound)
    ));
}

#[test]
fn a_preview_can_read_a_version_while_its_upload_is_confirmed() {
    preview_during_confirmation("/empty.dot", b"graph {}");
    preview_during_confirmation("/preview.webm", &data(13, 2_600_000));
}

fn preview_during_confirmation(path: &str, original: &[u8]) {
    use futures::FutureExt;

    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("preview@example.org"));
    let sync = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let file = put(&space, path, original.to_vec());
    let version = block_on(file.versions()).unwrap()[0].id;
    let revision = block_on(file.at(version)).unwrap();
    store.version_scans.set(0);
    store.yield_version_index.set(true);
    let mut stream = file.read_current_range(version, (0, 8));
    let mut read = Box::pin(stream.read_to_end());
    assert!(read.as_mut().now_or_never().is_none());
    assert!(!store.yield_version_index.get());
    store.yield_version_index.set(true);
    let mut full = Box::pin(revision.read_all());
    assert!(full.as_mut().now_or_never().is_none());
    assert!(!store.yield_version_index.get());
    // Both reads captured the local slot. Confirm the upload and make a
    // different version current before resuming either of them.
    block_on(sync.flush()).unwrap();
    put(&space, path, b"replacement".to_vec());
    assert_eq!(block_on(read).unwrap(), &original[..8]);
    assert_eq!(block_on(full).unwrap(), original);
    assert_eq!(store.version_scans.get(), 0);
    assert_eq!(block_on(file.read_all()).unwrap(), b"replacement");
}

#[test]
fn a_stale_index_cannot_substitute_another_revision_of_the_same_file() {
    use crate::store::{table::VERSION_IDX, version_idx_key};

    let (_, sync, space) = setup("stale@example.org");
    let file = put(&space, "/note", b"original".to_vec());
    let old = block_on(file.versions()).unwrap()[0].id;
    put(&space, "/note", b"replacement".to_vec());
    block_on(sync.flush()).unwrap();
    let new = block_on(file.versions()).unwrap()[0].id;
    assert_ne!(old, new);
    let db = &sync.inner.db;
    let slot = block_on(db.get(VERSION_IDX, &version_idx_key(&space.id(), &new)))
        .unwrap()
        .unwrap();
    let mut batch = crate::host::WriteBatch::default();
    batch.put(VERSION_IDX, version_idx_key(&space.id(), &old), slot);
    block_on(db.commit(batch)).unwrap();
    assert!(
        block_on(crate::versions::record_of(&sync.inner, &space.id(), &old))
            .unwrap()
            .is_none()
    );
    assert_eq!(block_on(file.read_all()).unwrap(), b"replacement");
}

#[test]
fn a_sized_download_keeps_its_original_revision() {
    let (_, sync, space) = setup("snapshot@example.org");
    let node = put(&space, "/small", b"first".to_vec());
    block_on(sync.flush()).unwrap();
    let (info, mut stream) = block_on(node.read_snapshot()).unwrap();
    assert_eq!(info.size, Some(5));
    put(&space, "/small", data(4, 400_000));
    block_on(sync.flush()).unwrap();
    assert_eq!(block_on(stream.read_to_end()).unwrap(), b"first");
    let later = block_on(node.read_snapshot()).unwrap().0;
    assert_eq!(later.size, Some(400_000));
    assert_ne!(info.version, later.version);
}

/// client.md C-10.1 / C-18.6 / C-18.7: an inline object (below 4096 bytes) and a
/// multi-chunk object are written, readable at once from the provisional layer, uploaded,
/// committed, and read on a second device through `chunks/read` with every check.
#[test]
fn seeking_a_replaced_file_cannot_mix_revisions() {
    let (_srv, _account, space) = setup("seek@example.org");
    let data = data(13, 2_600_000);
    let file = put(&space, "/preview.webm", data.clone());
    let first = block_on(file.conflicts()).unwrap()[0].id;
    let mut read = file.read_current_range(first, (101_749, 1_843_000));
    assert_eq!(
        block_on(read.read_to_end()).unwrap(),
        data[101_749..1_843_000]
    );
    let mut next = file.read_current_range(first, (1_843_000, 2_600_000));
    let replaced = put(&space, "/preview.webm", b"different file".to_vec());
    assert_eq!(file.id(), replaced.id());
    assert!(matches!(block_on(next.read_to_end()), Err(Error::NotFound)));
}

#[test]
fn put_flush_read_elsewhere() {
    let (srv, a, s) = setup("ann@example.org");
    let small = b"hello".to_vec();
    let big = data(1, 1_500_000);
    let n1 = put(&s, "/docs/a.txt", small.clone());
    let n2 = put(&s, "/docs/big.bin", big.clone());
    // C-11.2: the provisional layer serves reads before anything is uploaded.
    assert_eq!(block_on(n1.read_all()).unwrap(), small);
    assert_eq!(block_on(n2.read_all()).unwrap(), big);
    assert_eq!(
        block_on(n2.path()).unwrap().as_deref(),
        Some("/docs/big.bin")
    );
    let ls = block_on(s.list("/docs")).unwrap();
    assert_eq!(
        ls.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec!["a.txt", "big.bin"]
    );
    assert!(ls.iter().all(|e| e.kind == NodeKind::File));
    let v = block_on(n2.versions()).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].seq, None, "local until committed");
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    let v = block_on(n2.versions()).unwrap();
    assert!(v[0].seq.is_some());
    // The same owner on a second device (enrolled with the primary key) reads both.
    let b = crate::testing::flows::second_device(&srv, &a, "ann@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let m1 = block_on(bs.node("/docs/a.txt")).unwrap().unwrap();
    assert_eq!(block_on(m1.read_all()).unwrap(), small);
    let m2 = block_on(bs.node("/docs/big.bin")).unwrap().unwrap();
    assert_eq!(block_on(m2.read_all()).unwrap(), big);
    // Ranged reads (C-10.4 step 4): segment ranges and whole chunks.
    for (x, y) in [
        (0u64, 10u64),
        (70_000, 70_100),
        (262_100, 900_000),
        (1_499_990, 1_600_000),
    ] {
        let mut r = m2.read(Some((x, y)));
        let got = block_on(r.read_to_end()).unwrap();
        let y = y.min(big.len() as u64);
        assert_eq!(got, big[x as usize..y as usize], "range {x}..{y}");
    }
    let mut r = m2.read(Some((5, 5)));
    assert!(block_on(r.read_to_end()).unwrap().is_empty());
}

#[test]
fn read_to_reports_only_the_remaining_verified_range_and_stops_on_sink_error() {
    struct Full(usize);
    impl crate::ByteSink for Full {
        fn write<'a>(&'a mut self, _: &'a [u8]) -> crate::LocalFuture<'a, Result<(), HostError>> {
            self.0 += 1;
            Box::pin(std::future::ready(Err(HostError::Other(
                "disk full".into(),
            ))))
        }
    }

    let (srv, a, space) = setup("destination@example.org");
    let bytes = data(12, 5_000_000);
    let file = put(&space, "/file", bytes.clone());
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "destination@example.org");
    let peer = block_on(b.space("files")).unwrap();
    let remote = block_on(peer.node("/file")).unwrap().unwrap();
    let mut full = Full(0);
    assert!(
        matches!(block_on(remote.read_to(&mut full)), Err(Error::Host(HostError::Other(e))) if e == "disk full")
    );
    assert_eq!(full.0, 1);

    let mut sink = vec![13];
    let mut range = remote.read(Some((71, 4_200_000)));
    let first = block_on(range.next()).unwrap().unwrap();
    let start = 71 + first.len();
    assert!(start < 4_200_000);
    assert_eq!(
        block_on(range.read_to(&mut sink)).unwrap(),
        (4_200_000 - start) as u64
    );
    assert_eq!(sink[0], 13);
    assert_eq!(sink[1..], bytes[start..4_200_000]);
    assert_eq!(
        block_on(remote.read(Some((13, 10))).read_to(&mut full)).unwrap(),
        0
    );
    assert_eq!(full.0, 1);

    let past = block_on(file.versions()).unwrap()[0].id;
    put(&space, "/file", vec![7]);
    let prior = block_on(file.at(past)).unwrap();
    sink.clear();
    assert_eq!(
        block_on(prior.read_to(&mut sink)).unwrap(),
        bytes.len() as u64
    );
    assert_eq!(sink, bytes);
    sink.clear();
    assert_eq!(block_on(file.read_to(&mut sink)).unwrap(), 1);
    assert_eq!(sink, [7]);
}

#[test]
fn adapter_verification_can_fall_back_and_preserves_offline_cache() {
    use crate::testing::{TestIdTokens, config};
    use crate::{ChunkVerifier, Host, KeyChoice, TransferWorkers};
    use std::{cell::Cell, rc::Rc};

    #[derive(Clone, Default)]
    struct Workers(Rc<Cell<usize>>);
    impl TransferWorkers for Workers {
        fn verifier(&self, _: u64) -> Option<Rc<dyn ChunkVerifier>> {
            Some(Rc::new(self.clone()))
        }
    }
    impl ChunkVerifier for Workers {
        fn verify<'a>(
            &'a self,
            reference: &'a fsync_chunk::ChunkRef,
            sealed: &'a [u8],
        ) -> crate::LocalFuture<'a, Option<Vec<u8>>> {
            Box::pin(async move {
                let n = self.0.get();
                self.0.set(n + 1);
                if n.is_multiple_of(2) {
                    crate::testing::yield_now().await;
                    fsync_chunk::open_data_chunk(reference, sealed).ok()
                } else {
                    None
                }
            })
        }
    }

    let email = "workers@example.org";
    let (server, sender, space) = setup(email);
    let data = data(71, 11 << 20);
    put(&space, "/video", data.clone());
    block_on(sender.flush()).unwrap();
    let workers = Workers::default();
    let host = Host::new(server.clone(), MemoryStore::new(), server.clock.clone())
        .with_id_tokens(TestIdTokens::new(email))
        .with_transfer_workers(workers.clone());
    let receiver = block_on(Sync::open(config("receiver"), host)).unwrap();
    let request = block_on(receiver.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(
        sender
            .devices()
            .approve(&request.enrollment_id, KeyChoice::Primary),
    )
    .unwrap();
    block_on(receiver.await_enrollment()).unwrap();
    block_on(receiver.flush()).unwrap();
    let space = block_on(receiver.space("files")).unwrap();
    let file = block_on(space.node("/video")).unwrap().unwrap();
    assert_eq!(block_on(file.read_all()).unwrap(), data);
    assert!(workers.0.get() >= 2);
    server.set_intercept(|_| panic!("a verified download must be available offline"));
    assert_eq!(block_on(file.read_all()).unwrap(), data);
    let mut slice = Vec::new();
    block_on(file.read(Some((309, 10_000_001))).read_to(&mut slice)).unwrap();
    assert_eq!(slice, data[309..10_000_001]);
}

#[test]
fn rate_limited_preview_waits_only_for_short_delays_and_can_be_cancelled() {
    use std::cell::Cell;
    use std::rc::Rc;

    let email = "limited-preview@example.org";
    let (srv, a, s) = setup(email);
    let bytes = data(4, 260_000);
    put(&s, "/letter", bytes.clone());
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, email);
    let bs = block_on(b.space("files")).unwrap();
    let node = block_on(bs.node("/letter")).unwrap().unwrap();

    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let (cancel, cancelled) = futures::channel::oneshot::channel();
    let cancel = Cell::new(Some(cancel));
    srv.set_intercept(move |req| {
        if !req.url.ends_with("/chunks/read") {
            return None;
        }
        count.set(count.get() + 1);
        let seconds = match count.get() {
            1 => 42,
            2 => {
                cancel.take().unwrap().send(()).unwrap();
                5
            }
            3 => 2,
            _ => return None,
        };
        Some(crate::HttpResponse {
            status: 429,
            headers: vec![("retry-after".into(), seconds.to_string())],
            body: Vec::new(),
        })
    });

    let start = srv.clock.now.get();
    let error = block_on(node.read_all()).unwrap_err();
    assert_eq!(error.code(), Some(&crate::ProtoErrorCode::RateLimited));
    assert_eq!(error.problem().unwrap().retry_after, Some(42));
    assert_eq!(calls.get(), 1);
    assert_eq!(srv.clock.now.get(), start);
    let closed = block_on(
        b.inner
            .host
            .with_cancellable_reads(async move { cancelled.await.unwrap() }, node.read_all()),
    );
    assert!(matches!(closed, Err(Error::Host(HostError::Cancelled))));
    assert_eq!(calls.get(), 2);
    assert_eq!(srv.clock.now.get(), start);
    assert_eq!(block_on(node.read_all()).unwrap(), bytes);
    assert_eq!(srv.clock.now.get() - start, 2_000);
}

/// Cancelling a data fetch leaves a completed manifest in the cache and
/// doesn't cancel a later download or a read served entirely from disk.
#[test]
fn cancel_fetch_after_manifest() {
    use std::cell::Cell;
    use std::rc::Rc;

    let email = "preview@example.org";
    let (srv, a, s) = setup(email);
    let bytes = data(4, 260_000);
    put(&s, "/letter", bytes.clone());
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, email);
    let bs = block_on(b.space("files")).unwrap();
    let n = block_on(bs.node("/letter")).unwrap().unwrap();

    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let (cancel, cancelled) = futures::channel::oneshot::channel();
    let cancel = Cell::new(Some(cancel));
    srv.set_intercept(move |req| {
        if req.url.ends_with("/chunks/read") {
            count.set(count.get() + 1);
            if count.get() == 2 {
                cancel.take().unwrap().send(()).unwrap();
            }
        }
        None
    });
    let mut preview = n.read(None);
    let result = block_on(
        b.inner
            .host
            .with_cancellable_reads(async move { cancelled.await.unwrap() }, preview.next()),
    );
    assert!(matches!(
        result,
        Some(Err(Error::Host(HostError::Cancelled)))
    ));
    assert!(block_on(preview.next()).is_none());
    assert_eq!(calls.get(), 2);
    assert_eq!(block_on(n.read_all()).unwrap(), bytes);
    assert_eq!(calls.get(), 3, "retry reused the cached manifest");
    let mut cached = n.read(None);
    let hit = block_on(
        b.inner
            .host
            .with_cancellable_reads(std::future::ready(()), cached.read_to_end()),
    );
    assert_eq!(hit.unwrap(), bytes);
    assert_eq!(calls.get(), 3);
}

/// A stream can lose its whole prefetch window during a network change.
/// Keep the open version and the exact range, including its partial ends.
#[test]
fn resume_interrupted_range_after_progress() {
    use std::cell::Cell;
    use std::rc::Rc;

    let email = "resume-read@example.org";
    let (srv, a, s) = setup(email);
    let bytes = data(7, 13 << 20);
    put(&s, "/map", bytes.clone());
    block_on(a.flush()).unwrap();
    for stays_down in [false, true] {
        let b = crate::testing::flows::second_device(&srv, &a, email);
        let other = block_on(b.space("files")).unwrap();
        let node = block_on(other.node("/map")).unwrap().unwrap();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        srv.set_break_after(move |req| {
            if !req.url.ends_with("/chunks/read") {
                return false;
            }
            let n = count.get() + 1;
            count.set(n);
            // Let the signed manifest and the initial data group through.
            n == 3 || (stays_down && n > 3)
        });
        let (start, end) = (117_000, bytes.len() - 153_000);
        let mut stream = node.read(Some((start as u64, end as u64)));
        let mut got = block_on(stream.next()).unwrap().unwrap();
        let rest = block_on(stream.read_to_end());
        if stays_down {
            assert!(matches!(rest, Err(Error::Offline)));
            assert!(block_on(stream.next()).is_none());
            // At most one old window, then one conservative new probe.
            assert!((4..=3 + b.inner.host.stream_window).contains(&calls.get()));
        } else {
            got.extend(rest.unwrap());
            assert!(calls.get() >= 4);
            assert_eq!(got.len(), end - start);
            assert!(got == bytes[start..end]);
        }
        srv.set_break_after(|_| false);
    }
}

/// A cold preview can fault in a directory page before it opens the file.
/// Cancelling it must not affect a concurrent read on the same host.
#[test]
fn cancel_cold_page_only_for_its_preview() {
    use crate::tree::ClientPages;
    use fsync_prolly::{PageStore, StoreError};
    use std::cell::Cell;

    let (srv, a, s) = setup("pages@example.org");
    let pages = ClientPages::new(&a.inner, s.id(), s.confidentiality().unwrap());
    let bytes = vec![1, 2, 3];
    let id = fsync_chunk::chunk_id(&bytes);
    srv.state.borrow_mut().chunks.insert(id, bytes.clone());
    let ids = [id];
    let (cancel, cancelled) = futures::channel::oneshot::channel();
    let cancel = Cell::new(Some(cancel));
    srv.set_intercept(move |req| {
        if req.url.ends_with("/chunks/read")
            && let Some(tx) = cancel.take()
        {
            tx.send(()).unwrap();
        }
        None
    });
    let err = block_on(a.inner.host.with_cancellable_reads(
        async move { cancelled.await.unwrap() },
        pages.get_pages(&id, &ids),
    ))
    .unwrap_err();
    let is_cancelled = |error: StoreError| {
        matches!(error, StoreError::Backend(e)
        if matches!(e.downcast_ref::<Error>(), Some(Error::Host(HostError::Cancelled))))
    };
    assert!(is_cancelled(err));

    // Force a yield with a ready signal. An ambient signal held across an
    // await would also cut off the sibling fetch, leaving the cache cold.
    let preview = a
        .inner
        .host
        .with_cancellable_reads(std::future::ready(()), async {
            crate::testing::yield_now().await;
            pages.get_pages(&id, &ids).await
        });
    let (closed, normal) = block_on(async { futures::join!(preview, pages.get_pages(&id, &ids)) });
    assert!(is_cancelled(closed.unwrap_err()));
    assert_eq!(normal.unwrap(), vec![bytes]);
}

/// C-10.4 steps 2 and 6: retention removed the content → `VersionGone`; a tampered chunk
/// fails its checks and is never returned.
#[test]
fn read_gone_and_tampered() {
    let (srv, a, s) = setup("bea@example.org");
    let big = data(2, 600_000);
    put(&s, "/x.bin", big.clone());
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "bea@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let n = block_on(bs.node("/x.bin")).unwrap().unwrap();
    // Tampered ciphertext: the server flips a byte of every chunk it serves.
    srv.set_tamper(|req, resp| {
        if req.url.contains("/chunks/read") && resp.body.len() > 200 {
            let i = resp.body.len() - 100;
            resp.body[i] ^= 1;
        }
    });
    assert!(matches!(block_on(n.read_all()), Err(Error::Protocol(_))));
    srv.clear_tamper();
    // Gone: every chunk dropped.
    let ids: Vec<_> = srv.state.borrow().chunks.keys().copied().collect();
    for c in ids {
        srv.drop_chunk(&c);
    }
    assert!(matches!(block_on(n.read_all()), Err(Error::VersionGone)));
}

/// spec 5.3 / C-10.4 step 3: a version whose `edges_hash` differs from its manifest's edge
/// list fails with `FaultyWriter` and emits the event.
#[test]
fn faulty_writer_edges_hash() {
    let (_srv, a, s) = setup("cat@example.org");
    let n = put(&s, "/f.bin", data(3, 400_000));
    // Rewrite the local record's edges_hash (as if a writer registered another list).
    let v = block_on(n.versions()).unwrap()[0].id;
    let inner = &a.inner;
    let mut r = block_on(crate::versions::record_of(inner, &s.id(), &v))
        .unwrap()
        .unwrap();
    r.edges_hash = Some(fsync_proto::ids::EdgesHash([9; 32]));
    let loc = block_on(inner.db.get(
        crate::store::table::VERSION_IDX,
        &crate::store::version_idx_key(&s.id(), &v),
    ))
    .unwrap()
    .unwrap();
    let (node, seq, idx) = crate::store::parse_version_idx_value(&loc).unwrap();
    let mut b = crate::host::WriteBatch::default();
    crate::store::put_rec(
        &mut b,
        crate::store::table::VERSION,
        crate::store::version_key(&s.id(), &node, seq, idx),
        &r,
    );
    block_on(inner.db.commit(b)).unwrap();
    let mut ev = a.events();
    assert!(matches!(
        block_on(n.read_all()),
        Err(Error::FaultyWriter(_))
    ));
    let mut saw = false;
    while let Some(e) = ev.try_next() {
        saw |= matches!(e, Event::FaultyWriter { .. });
    }
    assert!(saw);
}

/// C-10.5 / spec 8.2–8.3: versions, restore, delete (tombstone + tree delete in one batch),
/// undelete (version with the tombstone as parent).
#[test]
fn versions_restore_delete_undelete() {
    let (_srv, a, s) = setup("dee@example.org");
    let n = put(&s, "/v.txt", b"one".to_vec());
    block_on(a.flush()).unwrap();
    let v1 = block_on(n.versions()).unwrap()[0].id;
    block_on(n.write(PutSource::Bytes(b"two".to_vec()), PutOptions::default())).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"two");
    let vs = block_on(n.versions()).unwrap();
    assert_eq!(vs.len(), 2);
    assert!(vs[0].is_head && !vs[1].is_head);
    assert_eq!(vs[0].parents, vec![v1]);
    // Old version readable through a view.
    assert_eq!(
        block_on(block_on(n.at(v1)).unwrap().read_all()).unwrap(),
        b"one"
    );
    // Restore: a new head with the old content and the current head as parent.
    let r = block_on(n.restore(v1)).unwrap();
    // A published version needs only a reference, even when available locally.
    assert_eq!(block_on(s.pending()).unwrap()[0].staged_files, 0);
    assert_eq!(block_on(n.read_all()).unwrap(), b"one");
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(n.conflicts()).unwrap()[0].id, r);
    // Delete: invisible to paths, reachable by ID, one batch with exactly two ops.
    let before = _srv.log_len(&s.id());
    block_on(n.delete()).unwrap();
    assert!(block_on(s.node("/v.txt")).unwrap().is_none());
    block_on(a.flush()).unwrap();
    assert_eq!(_srv.log_len(&s.id()), before + 1);
    let batch: fsync_proto::log::Batch =
        fsync_proto::from_slice(&_srv.log_bytes(&s.id(), before)).unwrap();
    assert_eq!(batch.ops.len(), 2);
    assert_eq!(batch.ops[0].kind(), fsync_proto::op::OpKind::Tombstone);
    assert_eq!(batch.ops[1].kind(), fsync_proto::op::OpKind::Tree);
    assert_eq!(batch.ops[0].node_tag, batch.ops[1].node_tag);
    assert_eq!(batch.ops[1].ct.len(), 256, "C-10.5: one padded block");
    let by_id = block_on(s.node_by_id(n.id())).unwrap().unwrap();
    assert_eq!(block_on(by_id.kind()).unwrap(), (NodeKind::File, true));
    assert!(matches!(
        block_on(n.conflicts()).unwrap()[0].kind,
        VersionKind::Tombstone
    ));
    // Undelete: restored with the newest content before the tombstone.
    block_on(n.undelete()).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"one");
    assert_eq!(block_on(n.path()).unwrap().as_deref(), Some("/v.txt"));
    // Deleting a folder (no versions) is a tree delete only.
    let f = block_on(s.mkdir("/empty")).unwrap();
    block_on(f.delete()).unwrap();
    block_on(a.flush()).unwrap();
    assert!(block_on(s.node("/empty")).unwrap().is_none());
    assert!(matches!(
        block_on(f.delete()),
        Err(Error::InvalidArgument(_))
    ));
}

#[test]
fn trash_plan_walks_live_descendants_in_pages_and_preserves_other_trash() {
    let (srv, a, s) = setup("owner@example.org");
    let parent = block_on(s.mkdir("/fieldwork")).unwrap();
    let separately = put(&s, "/fieldwork/old", vec![1]);
    let file = put(&s, "/fieldwork/data", vec![2]);
    let version = block_on(file.conflicts()).unwrap()[0].id;
    let mut tx = s.tx();
    for i in 0..260 {
        block_on(tx.mkdir(&format!("/fieldwork/set-{i}"))).unwrap();
    }
    block_on(tx.commit()).unwrap();
    block_on(separately.delete()).unwrap();
    block_on(parent.delete()).unwrap();
    let plan = block_on(s.plan_trash(&[parent.id()])).unwrap();
    assert_eq!((plan.items(), plan.shortcuts()), (262, 0));
    let before = srv.log_len(&s.id());
    block_on(s.discard_trash(plan)).unwrap();
    assert_eq!(srv.log_len(&s.id()) - before, 5);
    for id in [parent.id(), file.id()] {
        let entry = block_on(block_on(s.directory()).unwrap().entry(id)).unwrap();
        assert!(entry.discarded());
        assert!(block_on(s.plan_trash(&[id])).is_err());
    }
    assert!(matches!(
        block_on(file.restore_from_trash()),
        Err(Error::VersionGone)
    ));
    assert!(matches!(
        block_on(file.restore(version)),
        Err(Error::VersionGone)
    ));
    assert!(matches!(
        block_on(file.at(version)),
        Err(Error::VersionGone)
    ));
    assert!(block_on(file.versions()).unwrap().is_empty());
    assert!(block_on(separately.restore_from_trash()).unwrap());
    block_on(s.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "owner@example.org");
    let replica = block_on(b.space("files")).unwrap();
    let d = block_on(replica.directory()).unwrap();
    assert!(block_on(d.entry(parent.id())).unwrap().discarded());
    assert!(block_on(d.entry(file.id())).unwrap().discarded());
    assert!(!block_on(d.entry(separately.id())).unwrap().deleted);
}

#[test]
fn trash_preview_can_wait_for_a_local_move_without_flushing_or_discarding_it() {
    let (srv, a, s) = setup("owner@example.org");
    let file = put(&s, "/survey", vec![1, 2, 3]);
    block_on(a.flush()).unwrap();
    let before = srv.log_len(&s.id());
    block_on(file.delete()).unwrap();
    let roots = [file.id()];
    assert!(block_on(s.try_preview_trash(&roots)).unwrap().is_none());
    assert!(matches!(
        block_on(s.preview_trash(&roots)),
        Err(Error::InvalidArgument(reason)) if reason.contains("pending changes")
    ));
    assert_eq!(srv.log_len(&s.id()), before);
    assert_eq!(block_on(s.pending()).unwrap().len(), 1);
    block_on(s.flush()).unwrap();
    let plan = block_on(s.try_preview_trash(&roots)).unwrap().unwrap();
    assert_eq!((plan.items(), plan.shortcuts()), (1, 0));
    assert!(!block_on(file.restore_from_trash()).unwrap()); // Original parent is available.
    block_on(s.flush()).unwrap();
    assert_eq!(block_on(file.read_all()).unwrap(), vec![1, 2, 3]);
}

#[test]
fn trash_discard_cannot_rebase_over_another_devices_restore() {
    let (srv, a, s) = setup("owner@example.org");
    let file = put(&s, "/draft", vec![1, 2]);
    assert!(block_on(s.plan_trash(&[file.id()])).is_err());
    assert!(block_on(s.plan_trash(&[fsync_tree::ROOT])).is_err());
    block_on(file.delete()).unwrap();
    block_on(s.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "owner@example.org");
    let other = block_on(b.space("files")).unwrap();
    let plan = block_on(s.plan_trash(&[file.id()])).unwrap();
    let remote = block_on(other.node_by_id(file.id())).unwrap().unwrap();
    block_on(remote.restore_from_trash()).unwrap();
    block_on(other.flush()).unwrap();
    let before = srv.log_len(&s.id());
    assert!(matches!(
        block_on(s.discard_trash(plan)),
        Err(Error::InvalidArgument(_))
    ));
    assert_eq!(srv.log_len(&s.id()), before);
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert_eq!(block_on(file.read_all()).unwrap(), vec![1, 2]);
    // The rejected page must not consume a device sequence or block the outbox.
    block_on(file.delete()).unwrap();
    block_on(s.flush()).unwrap();
    assert_eq!(srv.log_len(&s.id()), before + 1);
}

#[test]
fn trash_late_signed_edits_and_creates_can_be_restored_or_discarded_again() {
    for created in [false, true] {
        for recover in [false, true] {
            let (srv, a, s) = setup("owner@example.org");
            // Exercise a still-current signed batch. A policy upgrade while
            // the edit is in flight is covered by the next test.
            block_on(s.enable_tree_v2()).unwrap();
            let target = if created {
                block_on(s.mkdir("/draft")).unwrap()
            } else {
                put(&s, "/draft", vec![1])
            };
            block_on(s.flush()).unwrap();
            let b = crate::testing::flows::second_device(&srv, &a, "owner@example.org");
            let bs = block_on(b.space("files")).unwrap();
            let path = if created { "/draft/late" } else { "/draft" };
            let late = put(&bs, path, vec![2, 3, 4]);
            // B has already signed its batch and must resend these bytes.
            srv.set_intercept(|req| {
                (req.method == crate::host::Method::Post && req.url.ends_with("/log")).then(|| {
                    crate::testing::flows::problem_resp(fsync_proto::ErrorCode::Unavailable)
                })
            });
            assert!(block_on(bs.flush()).is_err());
            assert_eq!(block_on(bs.pending()).unwrap()[0].state, "sent");
            srv.set_intercept(|_| None);
            block_on(target.delete()).unwrap();
            let plan = block_on(s.plan_trash(&[target.id()])).unwrap();
            block_on(s.discard_trash(plan)).unwrap();
            let trash = || block_on(block_on(s.directory()).unwrap().trash_roots()).unwrap();
            assert!(trash().is_empty());
            block_on(b.flush()).unwrap();
            block_on(a.flush()).unwrap();
            let node = block_on(s.node_by_id(late.id())).unwrap().unwrap();
            let entry = block_on(block_on(s.directory()).unwrap().entry(late.id())).unwrap();
            assert_eq!(trash(), vec![entry.clone()]);
            assert!(!entry.discarded());
            assert!(!block_on(node.versions()).unwrap().is_empty());
            let plan = block_on(s.plan_trash(&[late.id()])).unwrap();
            if recover {
                assert_eq!(block_on(node.restore_from_trash()).unwrap(), created);
                block_on(s.flush()).unwrap();
                let name = if created { "/late" } else { "/draft" };
                let restored = block_on(s.node(name)).unwrap().unwrap();
                assert_eq!(block_on(restored.read_all()).unwrap(), vec![2, 3, 4]);
                block_on(restored.delete()).unwrap();
                assert!(block_on(s.plan_trash(&[restored.id()])).is_ok());
            } else {
                block_on(s.discard_trash(plan)).unwrap();
                assert!(block_on(node.versions()).unwrap().is_empty());
                assert!(trash().is_empty());
            }
        }
    }
}

#[test]
fn trash_upgrade_preserves_staged_bytes_if_a_new_policy_invalidates_a_signed_edit() {
    let (srv, a, s) = setup("owner@example.org");
    let old = put(&s, "/draft", vec![1]);
    block_on(s.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "owner@example.org");
    let copy = block_on(b.space("files")).unwrap();
    put(&copy, "/draft", vec![2, 3, 4]);
    srv.set_intercept(|req| {
        (req.method == crate::host::Method::Post && req.url.ends_with("/log"))
            .then(|| crate::testing::flows::problem_resp(fsync_proto::ErrorCode::Unavailable))
    });
    assert!(block_on(copy.flush()).is_err());
    assert_eq!(block_on(copy.pending()).unwrap()[0].state, "sent");
    srv.set_intercept(|_| None);
    put(&copy, "/unrelated", vec![9]);
    block_on(old.delete()).unwrap();
    let plan = block_on(s.plan_trash(&[old.id()])).unwrap();
    block_on(s.discard_trash(plan)).unwrap();
    block_on(b.flush()).unwrap();
    let pending = block_on(copy.pending()).unwrap();
    assert_eq!(pending.len(), 1);
    let exported = block_on(b.export_pending_files(copy.id(), pending[0].intent)).unwrap();
    assert_eq!(exported[0].1, vec![2, 3, 4]);
    block_on(a.flush()).unwrap();
    let unrelated = block_on(s.node("/unrelated")).unwrap().unwrap();
    assert_eq!(block_on(unrelated.read_all()).unwrap(), vec![9]);
}

#[test]
fn discarded_parent_keeps_offline_creates_recoverable_without_blocking_the_queue() {
    for initially_in_trash in [false, true] {
        let email = "offline@example.org";
        let srv = server();
        let store = MemoryStore::new();
        let a = open(&srv, &store, email, "laptop");
        signed_up(&a);
        let s = block_on(a.create_space("files")).unwrap();
        block_on(s.mkdir("/old/sub")).unwrap();
        block_on(a.flush()).unwrap();
        let b = crate::testing::flows::second_device(&srv, &a, email);
        let remote = block_on(b.space("files")).unwrap();
        let root = block_on(remote.node("/old")).unwrap().unwrap();
        let large = data(17, 300_000);
        put(&s, "/old/sub/nested/draft", vec![1, 2]);
        put(&s, "/old/sub/nested/later", large.clone());
        put(&s, "/unrelated", vec![5]);
        block_on(root.delete()).unwrap();
        let plan = block_on(remote.plan_trash(&[root.id()])).unwrap();
        if initially_in_trash {
            block_on(a.flush()).unwrap();
            let rows = block_on(s.pending()).unwrap();
            assert_eq!(
                rows[0].blocked.as_ref().unwrap().as_str(),
                "destination_unreachable"
            );
            assert!(block_on(remote.node("/unrelated")).unwrap().is_none());
        }
        block_on(remote.discard_trash(plan)).unwrap();
        // There is room for the unrelated write, but not the doomed upload.
        let used = srv.state.borrow().used_bytes;
        srv.set_quota(Some(used + 4096));
        block_on(a.flush()).unwrap();
        block_on(b.flush()).unwrap();
        let node = block_on(remote.node("/unrelated"))
            .unwrap()
            .expect("unrelated upload");
        assert_eq!(block_on(node.read_all()).unwrap(), vec![5]);
        drop((s, a));

        let a = open(&srv, &store, email, "laptop");
        block_on(a.retry_blocked()).unwrap();
        block_on(a.flush()).unwrap();
        let rows = block_on(a.pending_writes()).unwrap();
        assert_eq!(rows.len(), 2);
        for ((space, row), bytes) in rows.iter().zip([vec![1, 2], large]) {
            assert!(row.recovery_only);
            assert_eq!(
                row.blocked.as_ref().unwrap().as_str(),
                "destination_discarded"
            );
            assert_eq!(
                block_on(a.export_pending_files(*space, row.intent)).unwrap()[0].1,
                bytes
            );
        }
    }
}

#[test]
fn trash_allows_unrelated_appends_but_requires_review_of_any_selected_change() {
    let (srv, a, s) = setup("owner@example.org");
    let parent = block_on(s.mkdir("/old")).unwrap();
    let child = put(&s, "/old/file", vec![1]);
    let other = put(&s, "/current", vec![2]);
    block_on(parent.delete()).unwrap();
    let plan = block_on(s.plan_trash(&[parent.id()])).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "owner@example.org");
    let remote = block_on(b.space("files")).unwrap();
    let set = |n: &crate::Node, x| {
        let r = block_on(remote.node_by_id(n.id())).unwrap().unwrap();
        block_on(r.meta().set("starred", MetaValue::Bool(x))).unwrap();
        block_on(remote.flush()).unwrap();
    };
    set(&other, true);
    let fresh = block_on(s.preview_trash(&[parent.id()])).unwrap();
    assert_eq!(fresh.id(), plan.id());
    set(&child, true);
    assert!(matches!(
        block_on(s.discard_trash(plan)),
        Err(Error::InvalidArgument(_))
    ));
    let changed = block_on(s.preview_trash(&[parent.id()])).unwrap();
    assert_ne!(fresh.id(), changed.id());
    set(&other, false);
    // The server now has a different log head. Only the unrelated record
    // changed, so the client can safely rebuild and sign the same selection.
    block_on(s.discard_trash(changed)).unwrap();
    assert!(block_on(child.versions()).unwrap().is_empty());
    assert_eq!(block_on(other.read_all()).unwrap(), vec![2]);
}

#[test]
fn trash_discard_can_free_space_without_dropping_a_quota_blocked_upload() {
    let (srv, a, s) = setup("owner@example.org");
    let old = put(&s, "/old", vec![1]);
    block_on(old.delete()).unwrap();
    block_on(s.flush()).unwrap();
    let used = srv.state.borrow().used_bytes;
    srv.set_quota(Some(used + 1000));
    let new = put(&s, "/new", data(7, 300_000));
    // A UI preview never starts a pending upload or waits for it to finish.
    assert!(matches!(
        block_on(s.preview_trash(&[old.id()])),
        Err(Error::InvalidArgument(_))
    ));
    block_on(a.flush()).unwrap();
    let blocked = block_on(s.pending()).unwrap().remove(0);
    assert_eq!(blocked.blocked, Some(fsync_proto::ErrorCode::QuotaExceeded));
    let plan = block_on(s.preview_trash(&[old.id()])).unwrap();
    block_on(s.discard_trash(plan)).unwrap();
    assert!(block_on(old.versions()).unwrap().is_empty());
    let pending = block_on(s.pending()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].intent, blocked.intent);
    assert_eq!(pending[0].blocked, blocked.blocked);
    srv.set_quota(None);
    block_on(a.retry_blocked()).unwrap();
    block_on(s.flush()).unwrap();
    assert_eq!(block_on(new.read_all()).unwrap(), data(7, 300_000));
}

#[test]
fn trash_can_sync_a_delete_made_after_an_unrelated_upload_hit_quota() {
    let (srv, a, s) = setup("owner@example.org");
    let old = put(&s, "/old", data(1, 400_000));
    block_on(a.flush()).unwrap();
    let used = srv.state.borrow().used_bytes;
    srv.set_quota(Some(used + 10_000));
    let new = put(&s, "/new", data(7, 300_000));
    block_on(a.flush()).unwrap();
    let blocked = block_on(s.pending()).unwrap().remove(0);
    assert_eq!(blocked.blocked, Some(fsync_proto::ErrorCode::QuotaExceeded));

    block_on(old.delete()).unwrap();
    let plan = block_on(s.preview_trash(&[old.id()])).unwrap();
    block_on(s.discard_trash(plan)).unwrap();
    assert!(block_on(old.versions()).unwrap().is_empty());
    let pending = block_on(s.pending()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].intent, blocked.intent);
    assert_eq!(pending[0].blocked, blocked.blocked);
    // Retention and object GC may have their own schedule.
    srv.set_quota(None);
    block_on(a.retry_blocked()).unwrap();
    block_on(s.flush()).unwrap();
    assert_eq!(block_on(new.read_all()).unwrap(), data(7, 300_000));
}

#[test]
fn quota_deletion_cannot_pass_a_pending_create_in_the_selected_folder() {
    let (srv, a, s) = setup("owner@example.org");
    let folder = block_on(s.mkdir("/folder")).unwrap();
    block_on(a.flush()).unwrap();
    let used = srv.state.borrow().used_bytes;
    srv.set_quota(Some(used + 1));
    put(&s, "/folder/new", data(7, 300_000));
    block_on(a.flush()).unwrap();
    block_on(folder.delete()).unwrap();
    let error = block_on(s.preview_trash(&[folder.id()])).err().unwrap();
    assert!(
        matches!(error,Error::InvalidArgument(ref msg) if msg.contains("pending change")),
        "{error:?}"
    );
    assert_eq!(block_on(s.pending()).unwrap().len(), 2);
}

#[test]
fn trash_receipts_in_verified_metadata_require_the_spaces_owner() {
    let (srv, a, s) = setup("owner@example.org");
    let (b, bs) = crate::invites::tests::join(&srv, &a, &s, "writer@example.org");
    let item = block_on(s.mkdir("/draft")).unwrap();
    block_on(item.delete()).unwrap();
    block_on(a.flush()).unwrap();
    block_on(b.flush()).unwrap();
    // Exercise the receive-side check independently of the reserved name
    // check on the public authoring API.
    block_on(bs.staged("test metadata".into(), async |_, _, stage| {
        stage
            .meta(
                item.id(),
                crate::trash::FIELD,
                Some(MetaValue::Bytes(vec![3; 16]).to_bytes()),
            )
            .await
    }))
    .unwrap();
    block_on(bs.flush()).unwrap();
    block_on(a.flush()).unwrap();
    for copy in [&s, &bs] {
        let rec = block_on(block_on(copy.directory()).unwrap().entry(item.id())).unwrap();
        assert!(rec.deleted && !rec.discarded());
    }
    let plan = block_on(s.plan_trash(&[item.id()])).unwrap();
    block_on(s.discard_trash(plan)).unwrap();
    block_on(b.flush()).unwrap();
    assert!(
        block_on(block_on(bs.directory()).unwrap().entry(item.id()))
            .unwrap()
            .discarded()
    );
}

#[test]
fn trash_stale_offline_restore_does_not_block_a_later_upload() {
    let (srv, a, s) = setup("owner@example.org");
    let item = put(&s, "/draft", vec![1]);
    assert!(
        block_on(
            item.meta()
                .set(crate::trash::FIELD, MetaValue::Bytes(vec![1; 16]))
        )
        .is_err()
    );
    block_on(item.delete()).unwrap();
    let plan = block_on(s.plan_trash(&[item.id()])).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "owner@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let remote = block_on(bs.node_by_id(item.id())).unwrap().unwrap();
    block_on(remote.restore_from_trash()).unwrap();
    put(&bs, "/unrelated", vec![2]);
    block_on(s.discard_trash(plan)).unwrap();
    assert!(block_on(item.meta().all()).unwrap().is_empty());
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let here = block_on(s.node("/unrelated")).unwrap().unwrap();
    assert_eq!(block_on(here.read_all()).unwrap(), vec![2]);
    assert!(block_on(s.node("/draft")).unwrap().is_none());
    let pending = block_on(bs.pending()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].blocked.as_ref().unwrap().as_str(),
        "restore_expired"
    );
}

/// spec 8.2 / C-10.5: concurrent writes from two devices leave two heads; the winner is the
/// later position; `resolve` merges them; a `Conflict` event is emitted.
#[test]
fn conflict_and_resolve() {
    let (srv, a, s) = setup("eve@example.org");
    let n = put(&s, "/c.txt", b"base".to_vec());
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "eve@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let nb = block_on(bs.node("/c.txt")).unwrap().unwrap();
    let mut ev = a.events();
    block_on(n.write(PutSource::Bytes(b"from a".to_vec()), PutOptions::default())).unwrap();
    block_on(nb.write(PutSource::Bytes(b"from b".to_vec()), PutOptions::default())).unwrap();
    block_on(a.flush()).unwrap();
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let heads = block_on(n.conflicts()).unwrap();
    assert_eq!(heads.len(), 2);
    assert_eq!(
        block_on(n.read_all()).unwrap(),
        b"from b",
        "the later batch wins"
    );
    let mut saw = false;
    while let Some(e) = ev.try_next() {
        saw |= matches!(e, Event::Conflict { .. });
    }
    assert!(saw);
    // A non-head cannot be kept.
    let old = block_on(n.versions()).unwrap().last().unwrap().id;
    assert!(matches!(
        block_on(n.resolve(old)),
        Err(Error::InvalidArgument(_))
    ));
    block_on(n.resolve(heads[1].id)).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(n.conflicts()).unwrap().len(), 1);
    assert_eq!(block_on(n.read_all()).unwrap(), b"from a");
}

/// C-3.7 / C-11.2: a transaction resolves paths against its own earlier ops and becomes
/// exactly one batch; dropping it discards it; oversize transactions fail.
#[test]
fn transactions() {
    let (srv, a, s) = setup("fay@example.org");
    let before = srv.log_len(&s.id());
    let mut tx = s.tx();
    let d = block_on(tx.mkdir("/t/u")).unwrap();
    let f = block_on(tx.put(
        "/t/u/f.txt",
        PutSource::Bytes(b"x".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    tx.meta_set(f.id(), "color", MetaValue::Text("red".into()));
    block_on(tx.rename(d.id(), "w")).unwrap();
    block_on(tx.commit()).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(
        srv.log_len(&s.id()),
        before + 1,
        "one transaction, one batch"
    );
    let f2 = block_on(s.node("/t/w/f.txt")).unwrap().unwrap();
    assert_eq!(f2.id(), f.id());
    assert_eq!(
        block_on(f2.meta().get("color")).unwrap(),
        Some(MetaValue::Text("red".into()))
    );
    assert_eq!(
        block_on(f2.meta().all()).unwrap(),
        vec![("color".to_string(), MetaValue::Text("red".into()))]
    );
    block_on(f2.meta().remove("color")).unwrap();
    assert_eq!(block_on(f2.meta().get("color")).unwrap(), None);
    // Reserved names are refused at commit.
    let mut tx = s.tx();
    tx.meta_set(f.id(), "fsync.x", MetaValue::Int(1));
    assert!(matches!(
        block_on(tx.commit()),
        Err(Error::InvalidArgument(_))
    ));
    // Dropped: nothing queued.
    let mut tx = s.tx();
    block_on(tx.mkdir("/dropped")).unwrap();
    drop(tx);
    assert!(block_on(s.node("/dropped")).unwrap().is_none());
    // Moves within the tx see the tx's folders.
    let mut tx = s.tx();
    block_on(tx.mkdir("/dest")).unwrap();
    block_on(tx.move_to(f.id(), "/dest")).unwrap();
    block_on(tx.commit()).unwrap();
    assert_eq!(block_on(f.path()).unwrap().as_deref(), Some("/dest/f.txt"));
    // A batch too large for limits.max_batch_bytes (1 MiB in the fake) is refused.
    let mut tx = s.tx();
    for i in 0..300 {
        tx.meta_set(f.id(), &format!("k{i}"), MetaValue::Bytes(vec![0; 4000]));
    }
    assert!(matches!(block_on(tx.commit()), Err(Error::TxTooLarge)));
}

/// C-11.3: path syntax and duplicate names (lowest `node_id` wins).
#[test]
fn paths() {
    let (_srv, _a, s) = setup("gus@example.org");
    for bad in ["", "a", "/a/", "//a", "/a/./b", "/a/../b", "/a\0b"] {
        assert!(
            matches!(block_on(s.node(bad)), Err(Error::InvalidArgument(_))),
            "{bad:?}"
        );
    }
    assert_eq!(
        block_on(s.node("/")).unwrap().unwrap().id(),
        fsync_tree::ROOT
    );
    // Two folders named "d" (as two offline devices would create): the lower ID wins.
    let mut tx = s.tx();
    let d1 = block_on(tx.mkdir("/d")).unwrap();
    block_on(tx.commit()).unwrap();
    let inner = s.inner.clone();
    let c = inner.space_cell(&s.id()).unwrap();
    let mut st = block_on(c.state.lock());
    let prov = block_on(crate::tree::prov_locked(&inner, &c, &mut st)).unwrap();
    let mut stage = crate::objects::Stage::new(&inner, &c, &prov).unwrap();
    let d2 = crate::objects::new_node_id().unwrap();
    block_on(stage.tree(fsync_tree::TreeOp::Create {
        node: d2,
        parent: fsync_tree::ROOT,
        name: "d".into(),
        kind: fsync_tree::kind::FOLDER,
    }))
    .unwrap();
    block_on(stage.commit(&inner, &c, "dup".into())).unwrap();
    drop(st);
    let got = block_on(s.node("/d")).unwrap().unwrap().id();
    assert_eq!(got, d1.id().min(d2));
    assert_eq!(block_on(s.list("/")).unwrap().len(), 2);
    // Writing through a file component is refused.
    put(&s, "/file", b"x".to_vec());
    assert!(matches!(
        block_on(s.put("/file/x", PutSource::Bytes(vec![1]), PutOptions::default())),
        Err(Error::InvalidArgument(_))
    ));
}

struct Slow(Vec<u8>, usize);

#[test]
fn cancelling_an_older_upload_keeps_chunks_in_use_by_a_new_write() {
    let (_, sync, space) = setup("staging@example.org");
    let bytes = data(55, 10 << 20);
    put(&space, "/first", bytes.clone());
    let id = block_on(space.pending()).unwrap()[0].intent;
    // The second writer is between the last disk write and the local commit.
    // It has no outbox rows yet, but shares content with the older upload.
    let cell = space.cell().unwrap();
    let second = block_on(super::prechunk(
        &sync.inner,
        &cell,
        PutSource::Bytes(bytes.clone()),
        &Default::default(),
        super::Destination::Path("/second"),
        None,
    ))
    .unwrap();
    block_on(space.cancel_pending(id)).unwrap();
    let node = block_on(space.staged("second".into(), async |inner, c, stage| {
        stage
            .put(inner, c, "/second", second, Default::default())
            .await
    }))
    .unwrap();
    assert_eq!(block_on(space.node_handle(node).read_all()).unwrap(), bytes);
    block_on(sync.flush()).unwrap();
    assert!(
        block_on(sync.inner.db.blob_list(crate::BlobKind::Pending))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn staging_can_reclaim_cache_but_never_pending_or_pinned_data() {
    use crate::host::{BlobKind, LocalStore};
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("room@example.org"));
    let sync = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let queued = put(&space, "/queued", data(41, 128_000));
    let id = [74; 32];
    block_on(store.blob_put(BlobKind::Pinned, &id, b"pinned")).unwrap();
    block_on(super::cache::put(&sync.inner, &id, b"replaceable")).unwrap();
    assert_ne!(sync.inner.cache_lru.borrow().total(), 0);

    store.pending_groups.borrow_mut().clear();
    store.fail_pending_group.set(Some(1));
    let bytes = data(31, 127_000);
    let file = put(&space, "/new", bytes.clone());
    assert_eq!(store.pending_groups.borrow().len(), 2);
    assert_eq!(sync.inner.cache_lru.borrow().total(), 0);
    assert!(
        block_on(store.blob_list(BlobKind::Cache))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        block_on(store.blob_get(BlobKind::Pinned, &id))
            .unwrap()
            .unwrap(),
        b"pinned"
    );
    assert_eq!(block_on(queued.read_all()).unwrap(), data(41, 128_000));
    assert_eq!(block_on(file.read_all()).unwrap(), bytes);
    block_on(sync.flush()).unwrap();
}

#[test]
fn regular_inputs_share_durable_groups_and_fail_before_publication() {
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("groups@example.org"));
    let sync = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let bytes = data(8, 22 << 20);
    for source in [
        PutSource::Bytes(bytes.clone()),
        PutSource::Reader(Box::new(Slow(bytes.clone(), 0))),
    ] {
        store.pending_groups.borrow_mut().clear();
        store.fail_pending_group.set(Some(2));
        assert!(matches!(
            block_on(space.put("/bad", source, Default::default())),
            Err(Error::Store(crate::StoreError::QuotaExceeded))
        ));
        assert!(block_on(space.node("/bad")).unwrap().is_none());
        assert!(block_on(space.pending()).unwrap().is_empty());
    }
    store.fail_pending_group.set(None);
    store.pending_groups.borrow_mut().clear();
    let file = block_on(space.put(
        "/ok",
        PutSource::Reader(Box::new(Slow(bytes.clone(), 0))),
        Default::default(),
    ))
    .unwrap();
    assert_eq!(block_on(file.read_all()).unwrap(), bytes);
    let groups = store.pending_groups.borrow();
    assert!((2..=6).contains(&groups.len()), "{groups:?}");
    assert!(groups.iter().all(|&n| n > 1 && n <= 20));
}

#[test]
fn a_bad_source_length_is_an_error_instead_of_a_panic() {
    struct Bad;
    impl ByteSource for Bad {
        fn read<'a>(
            &'a mut self,
            _: &'a mut [u8],
        ) -> crate::LocalFuture<'a, Result<usize, HostError>> {
            Box::pin(async { Ok(usize::MAX) })
        }
    }
    let (_, _, space) = setup("length@example.org");
    let result = block_on(space.put("/bad", PutSource::Reader(Box::new(Bad)), Default::default()));
    assert!(matches!(result, Err(Error::InvalidArgument(_))));
    assert!(block_on(space.pending()).unwrap().is_empty());
}

impl ByteSource for Slow {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> futures::future::LocalBoxFuture<'a, Result<usize, HostError>> {
        Box::pin(async move {
            let n = buf.len().min(7919).min(self.0.len() - self.1);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        })
    }
}

/// C-10.1 step 3: a streamed source chunks exactly like the same bytes in memory (the
/// writer consumes prefixes), and media type and mtime are recorded.
#[test]
fn streamed_source_and_options() {
    let (_srv, a, s) = setup("hal@example.org");
    let d = data(4, 700_000);
    let n = block_on(s.put(
        "/s.bin",
        PutSource::Reader(Box::new(Slow(d.clone(), 0))),
        PutOptions {
            meta: vec![("tag".into(), MetaValue::Bool(true))],
            media_type: Some("image/png".into()),
            mtime_ms: Some(1234),
        },
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), d);
    match &block_on(n.versions()).unwrap()[0].kind {
        VersionKind::Content {
            size,
            media_type,
            mtime_ms,
            ..
        } => {
            assert_eq!(*size, 700_000);
            assert_eq!(media_type, "image/png");
            assert_eq!(*mtime_ms, 1234);
        }
        k => panic!("{k:?}"),
    }
    assert_eq!(
        block_on(n.meta().get("tag")).unwrap(),
        Some(MetaValue::Bool(true))
    );
}

/// C-10.2: chunks the server already has are not uploaded again (`chunks/have`); edges are
/// registered once per manifest; a cancelled write removes its intent, job and records.
#[test]
fn upload_dedup_and_cancel() {
    let (srv, a, s) = setup("ida@example.org");
    let d = data(5, 900_000);
    put(&s, "/1.bin", d.clone());
    block_on(a.flush()).unwrap();
    let puts = |srv: &crate::testing::fake::FakeServer| {
        srv.state
            .borrow()
            .log
            .iter()
            .filter(|(m, p)| *m == crate::host::Method::Put && p.ends_with("/chunks"))
            .count()
    };
    let p0 = puts(&srv);
    put(&s, "/2.bin", d.clone());
    block_on(a.flush()).unwrap();
    // Only the new root manifest (new FK) is uploaded; every data chunk is held.
    assert_eq!(puts(&srv), p0 + 1);
    // Cancel a queued write.
    let n = put(&s, "/3.bin", data(6, 10_000));
    let pend = block_on(s.pending()).unwrap();
    assert_eq!(pend.len(), 1);
    block_on(s.cancel_pending(pend[0].intent)).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert!(block_on(s.node("/3.bin")).unwrap().is_none());
    assert!(block_on(n.versions()).unwrap().is_empty());
    let inner = &a.inner;
    assert!(
        block_on(
            inner
                .db
                .scan(crate::store::table::PENDING_OBJ, &[], None, 10)
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn cancelling_a_local_restore_preserves_the_original_shared_chunks() {
    use crate::host::BlobKind;
    let (srv, a, s) = setup("local-restore@example.org");
    let n = put(&s, "/draft", vec![1]);
    block_on(a.flush()).unwrap();
    let peer = crate::testing::flows::second_device(&srv, &a, "local-restore@example.org");
    let bytes = data(27, 1_300_000);
    block_on(async {
        let local = n
            .write(PutSource::Bytes(bytes.clone()), PutOptions::default())
            .await
            .unwrap();
        let pending = || a.inner.db.blob_list(BlobKind::Pending);
        let mut original = pending().await.unwrap();
        original.sort();
        assert!(original.len() > 1);
        let copy = n.restore(local).await.unwrap();
        assert_ne!(local, copy);
        // Each version needs its own manifest. Data chunks deduplicate.
        assert_eq!(pending().await.unwrap().len(), original.len() + 1);
        let jobs = s.pending().await.unwrap();
        assert_eq!(jobs.len(), 2);
        s.cancel_pending(jobs[1].intent).await.unwrap();
        let mut left = pending().await.unwrap();
        left.sort();
        assert_eq!(left, original);
        assert_eq!(n.read_all().await.unwrap(), bytes);
        a.flush().await.unwrap();
        assert!(pending().await.unwrap().is_empty());
        peer.flush().await.unwrap();
        let space = peer.space_by_id(s.id()).await.unwrap();
        let file = space.node("/draft").await.unwrap().unwrap();
        assert_eq!(file.conflicts().await.unwrap()[0].id, local);
        assert_eq!(file.read_all().await.unwrap(), bytes);
    });
}

/// C-16.4 / C-17.4: `quota_exceeded` on the reservation blocks the intent and emits
/// `WriteBlocked`; `retry_blocked` after the quota is raised completes it.
#[test]
fn quota_blocks_then_retries() {
    let (srv, a, s) = setup("jon@example.org");
    let used = srv.state.borrow().used_bytes;
    srv.set_quota(Some(used + 1000));
    let mut ev = a.events();
    let n = put(&s, "/q.bin", data(7, 300_000));
    block_on(a.flush()).unwrap();
    let pend = block_on(s.pending()).unwrap();
    assert_eq!(pend[0].state, "blocked");
    assert_eq!(pend[0].blocked, Some(fsync_proto::ErrorCode::QuotaExceeded));
    let mut saw = false;
    while let Some(e) = ev.try_next() {
        saw |= matches!(e, Event::WriteBlocked { .. });
    }
    assert!(saw);
    srv.set_quota(None);
    block_on(a.retry_blocked()).unwrap();
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert_eq!(block_on(n.read_all()).unwrap().len(), 300_000);
}

/// C-10.2 step 2: a `PUT` that never reaches the server leaves its reservation open. The
/// retries use that one instead of holding more bytes each time.
#[test]
fn interrupted_uploads_resume_their_reservation() {
    for expired in [false, true] {
        let (srv, a, s) = setup("cut@example.org");
        let n = put(&s, "/cut.bin", data(7, 300_000));
        let cuts = std::rc::Rc::new(std::cell::Cell::new(5));
        let upload = |req: &crate::host::HttpRequest| req.url.contains("/chunks?reservation=");
        let left = cuts.clone();
        srv.set_intercept(move |req| {
            (upload(req) && left.get() > 0)
                .then(|| crate::testing::flows::problem_resp(crate::ProtoErrorCode::Internal))
        });
        let (left, state) = (cuts.clone(), srv.clone());
        srv.set_break_after(move |req| {
            let cut = upload(req) && left.get() > 0;
            if cut {
                left.set(left.get() - 1);
                if expired && left.get() == 0 {
                    state.state.borrow_mut().reservations.clear();
                }
            }
            cut
        });
        let start = srv.state.borrow().log.len();
        block_on(a.flush()).unwrap();
        assert_eq!(cuts.get(), 0);
        assert!(block_on(s.pending()).unwrap().is_empty());
        assert_eq!(block_on(n.read_all()).unwrap().len(), 300_000);
        let state = srv.state.borrow();
        let made = state.log[start..]
            .iter()
            .filter(|(_, path)| path.ends_with("/reservations"))
            .count();
        assert_eq!(made, 1 + usize::from(expired));
        assert!(state.reservations.is_empty());
    }
}

/// A stalled body or a busy server may answer before it can authenticate
/// the whole upload. Only a fully drained decline can return unused bytes.
#[test]
fn temporary_upload_responses_reuse_the_open_reservation() {
    use crate::ProtoErrorCode::{Internal, RateLimited, Unavailable};
    for (code, drained) in [
        (Unavailable, false),
        (RateLimited, false),
        (Internal, false),
        (Unavailable, true),
        (RateLimited, true),
    ] {
        let (srv, sync, space) = setup("stalled@example.org");
        let bytes = data(3, 300_000);
        let file = put(&space, "/notes.bin", bytes.clone());
        let busy = std::rc::Rc::new(std::cell::Cell::new(2));
        let left = busy.clone();
        let state = srv.state.clone();
        let refusal = code.clone();
        srv.set_intercept(move |req| {
            (req.url.contains("/chunks?reservation=") && left.get() > 0).then(|| {
                left.set(left.get() - 1);
                if drained && left.get() == 0 {
                    state.borrow_mut().reservations.clear();
                }
                crate::testing::flows::problem_resp(refusal.clone())
            })
        });
        let start = srv.state.borrow().log.len();
        block_on(sync.flush()).unwrap();
        srv.set_intercept(|_| None);
        assert_eq!(busy.get(), 0);
        assert!(block_on(space.pending()).unwrap().is_empty());
        assert_eq!(block_on(file.read_all()).unwrap(), bytes);
        let state = srv.state.borrow();
        let reservations = state.log[start..]
            .iter()
            .filter(|(_, path)| path.ends_with("/reservations"))
            .count();
        assert_eq!(reservations, 1 + usize::from(drained), "{code:?}");
        assert!(state.reservations.is_empty(), "{code:?}");
    }
}

/// C-17.4 `rate_limited`: a full reservation cap delays a write instead of blocking it.
#[test]
fn a_full_reservation_cap_delays_the_write() {
    let (srv, a, s) = setup("cap@example.org");
    let n = put(&s, "/later.bin", data(7, 300_000));
    let full = std::rc::Rc::new(std::cell::Cell::new(3));
    let left = full.clone();
    srv.set_intercept(move |req| {
        (req.url.ends_with("/reservations") && left.get() > 0).then(|| {
            left.set(left.get() - 1);
            let code = crate::ProtoErrorCode::RateLimited;
            let mut reply = crate::testing::flows::problem_resp(code);
            reply.headers.push(("retry-after".into(), "60".into()));
            reply
        })
    });
    let start = a.inner.now_ms();
    block_on(a.flush()).unwrap();
    assert_eq!(full.get(), 0);
    assert!(a.inner.now_ms() - start >= 180_000);
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert_eq!(block_on(n.read_all()).unwrap().len(), 300_000);
}

/// C-3.1 / C-16.4: `flush()` ends once every queue is empty or stopped at a blocked
/// intent, even with intents queued behind the blocked one (it used to spin until "did
/// not converge"); they commit once the block is lifted.
#[test]
fn flush_ends_with_intents_behind_a_blocked_one() {
    let (srv, a, s) = setup("lea@example.org");
    let used = srv.state.borrow().used_bytes;
    srv.set_quota(Some(used + 1000));
    let n = put(&s, "/q.bin", data(9, 300_000));
    let mut tx = s.tx();
    tx.meta_set(n.id(), "behind", MetaValue::Bool(true));
    block_on(tx.commit()).unwrap();
    block_on(a.flush()).unwrap();
    let pend = block_on(s.pending()).unwrap();
    assert_eq!(pend.len(), 2);
    assert_eq!(pend[0].state, "blocked");
    srv.set_quota(None);
    block_on(a.retry_blocked()).unwrap();
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
}

/// C-17.4 `missing_chunk` on edges: the upload is redone (the server lost a chunk between
/// `PUT` and edges).
#[test]
fn missing_chunk_redo() {
    let (srv, a, s) = setup("kim@example.org");
    let srv2 = srv.clone();
    let dropped = std::rc::Rc::new(std::cell::Cell::new(false));
    let d2 = dropped.clone();
    srv.set_intercept(move |req| {
        if req.url.contains("/edges") && !d2.get() {
            d2.set(true);
            let ids: Vec<_> = srv2.state.borrow().chunks.keys().copied().collect();
            for c in ids {
                srv2.drop_chunk(&c);
            }
        }
        None
    });
    let n = put(&s, "/m.bin", data(8, 300_000));
    block_on(a.flush()).unwrap();
    assert!(dropped.get());
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert_eq!(block_on(n.read_all()).unwrap().len(), 300_000);
}

/// client.md C-21 W-4 natively (the wasm smoke test runs the same scenario under node).
#[test]
fn offline_space_w4() {
    block_on(crate::testing::smoke::offline_space(1 << 20));
}

/// C-17.4 `missing_chunk` on a log append of an intent without uploads (a restore whose
/// manifest the server no longer holds): the intent is dropped and `WriteBlocked` reports
/// it (C-10.5 `VersionGone` class).
#[test]
fn restore_of_removed_manifest_is_dropped() {
    let (srv, a, s) = setup("lou@example.org");
    let n = put(&s, "/r.txt", b"one".to_vec());
    block_on(a.flush()).unwrap();
    let v1 = block_on(n.versions()).unwrap()[0].id;
    block_on(n.write(PutSource::Bytes(b"two".to_vec()), PutOptions::default())).unwrap();
    block_on(a.flush()).unwrap();
    // Retention removed v1's manifest.
    let m = block_on(crate::versions::record_of(&a.inner, &s.id(), &v1))
        .unwrap()
        .unwrap()
        .manifest_id
        .unwrap();
    srv.state.borrow_mut().manifests.remove(&m);
    let mut ev = a.events();
    block_on(n.restore(v1)).unwrap();
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    let mut saw = false;
    while let Some(e) = ev.try_next() {
        saw |= matches!(
            e,
            Event::WriteBlocked {
                code: fsync_proto::ErrorCode::MissingChunk,
                ..
            }
        );
    }
    assert!(saw);
    assert_eq!(block_on(n.read_all()).unwrap(), b"two");
}

/// C-10.4 step 4 regression: repeated content references one chunk from several spans of a
/// ranged read (a partial span wanting segments and whole spans of the same chunk). The
/// request names each chunk once and every span is served from the one verified fetch.
#[test]
fn ranged_read_of_repeated_chunks() {
    let (srv, a, s) = setup("rep@example.org");
    let zeros = vec![0u8; 12 << 20];
    put(&s, "/zeros.img", zeros.clone());
    block_on(a.flush()).unwrap();
    let b = crate::testing::flows::second_device(&srv, &a, "rep@example.org");
    let bs = block_on(b.space("files")).unwrap();
    let n = block_on(bs.node("/zeros.img")).unwrap().unwrap();
    let len = zeros.len() as u64;
    for (x, y) in [(100u64, len - 100), (10, 20), (4 << 20, (8 << 20) + 5)] {
        let mut r = n.read(Some((x, y)));
        let got = block_on(r.read_to_end()).unwrap();
        assert_eq!(got.len() as u64, y - x, "range {x}..{y}");
        assert!(got.iter().all(|&c| c == 0));
    }
    assert_eq!(block_on(n.read_all()).unwrap(), zeros);
}

/// ROB-2 regression (C-16.5 "It deletes the intent, its `UploadJob`s and local version
/// records in one commit"; C-16.4): cancelling an intent while the outbox worker uploads it
/// leaves it cancelled; the worker neither writes it back as ready nor blocks the queue
/// with it, and its job rows and pending blobs are gone.
#[test]
fn cancel_during_upload_stays_cancelled() {
    let (_srv, a, s) = setup("cu-a@example.org");
    put(&s, "/big.bin", data(7, 1_500_000));
    let id = block_on(s.pending()).unwrap()[0].intent;
    let driver = async {
        for _ in 0..10_000 {
            let p = s.pending().await.unwrap();
            if p.first().is_some_and(|w| w.state == "uploading") {
                return s.cancel_pending(id).await;
            }
            crate::testing::yield_now().await;
        }
        panic!("never saw the intent uploading");
    };
    let (f, c) = block_on(futures::future::join(a.flush(), driver));
    f.unwrap();
    c.unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert!(a.status().blocked.is_empty());
    let jobs = block_on(
        a.inner
            .db
            .scan(crate::store::table::PENDING_OBJ, &[], None, usize::MAX),
    )
    .unwrap();
    assert!(jobs.is_empty(), "no orphaned upload job");
    assert!(block_on(s.node("/big.bin")).unwrap().is_none());
    // The queue still works.
    put(&s, "/after.txt", b"x".to_vec());
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
}

/// PORT-2 regression (C-10.1 step 6, C-11.2): a local write does not rebuild the
/// provisional layer from the whole outbox; the stage's fork becomes the layer, so the
/// number of outbox scans does not grow with the number of queued writes.
#[test]
fn writes_do_not_rescan_the_outbox() {
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("ws@example.org"));
    let a = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    put(&s, "/0", b"0".to_vec());
    let before = store.outbox_scans.get();
    for i in 1..60 {
        put(&s, &format!("/{i}"), vec![i as u8; 10]);
    }
    let scans = store.outbox_scans.get() - before;
    assert!(scans < 5, "{scans} outbox scans for 59 writes");
    // The layer is still right: every write is visible, and survives a rebuild.
    assert_eq!(block_on(s.list("/")).unwrap().len(), 60);
    crate::tree::invalidate(&a.inner.space_cell(&s.id()).unwrap());
    assert_eq!(block_on(s.list("/")).unwrap().len(), 60);
    assert_eq!(a.status().pending_batches, 60);
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.list("/")).unwrap().len(), 60);
    assert_eq!(a.status().pending_batches, 0);
}

/// PORT-3 regression (C-5.5, C-10.6): opening sizes the cache LRU from stored rows, without
/// reading any `Cache` blob; eviction still works after the restart.
#[test]
fn open_does_not_read_cache_blobs() {
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let open_a = |store: &crate::testing::CountingStore| {
        let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
            .with_id_tokens(crate::testing::TestIdTokens::new("oc@example.org"));
        block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap()
    };
    let a = open_a(&store);
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    put(&s, "/big.bin", data(5, 1_500_000));
    block_on(a.flush()).unwrap();
    let cached = block_on(crate::host::LocalStore::blob_list(
        &store.inner,
        crate::host::BlobKind::Cache,
    ))
    .unwrap();
    assert!(!cached.is_empty(), "committed chunks moved to the cache");
    let total = a.inner.cache_lru.borrow().total();
    drop(a);
    store.cache_gets.set(0);
    let a = open_a(&store);
    assert_eq!(store.cache_gets.get(), 0, "no Cache blob read at open");
    assert_eq!(a.inner.cache_lru.borrow().total(), total);
}

/// PORT-4 regression (C-10.2 step 4): moving a committed object's chunks from `Pending` to
/// `Cache` reads the remaining upload jobs once, not once per chunk.
#[test]
fn commit_scans_pending_jobs_once() {
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("cp@example.org"));
    let a = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    put(&s, "/big.bin", data(9, 12_000_000));
    let chunks = block_on(
        a.inner
            .db
            .scan(crate::store::table::PENDING_OBJ, &[], None, usize::MAX),
    )
    .unwrap()
    .iter()
    .map(|(_, v)| {
        fsync_proto::from_slice::<crate::store::UploadJob>(v)
            .unwrap()
            .chunks
            .len()
    })
    .sum::<usize>();
    assert!(chunks >= 6, "{chunks}");
    store.pending_scans.set(0);
    block_on(a.flush()).unwrap();
    let scans = store.pending_scans.get() as usize;
    assert!(
        scans < chunks,
        "{scans} pending_obj scans for {chunks} chunks"
    );
}

/// A source that records whether the space mutex was free on every read.
struct Probe {
    data: Vec<u8>,
    off: usize,
    cell: std::rc::Rc<crate::inner::SpaceCell>,
    held: std::rc::Rc<std::cell::Cell<bool>>,
}

impl ByteSource for Probe {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> futures::future::LocalBoxFuture<'a, Result<usize, HostError>> {
        Box::pin(async move {
            if self.cell.state.try_lock().is_none() {
                self.held.set(true);
            }
            let n = buf.len().min(65_536).min(self.data.len() - self.off);
            buf[..n].copy_from_slice(&self.data[self.off..self.off + n]);
            self.off += n;
            Ok(n)
        })
    }
}

/// PORT-5 regression (C-10.1 step 3; C-2.11 tolerates network I/O under the space lock, not
/// a host stream): `put` and `Node::write` read the host stream without holding the space
/// mutex, so the space's commits, pushes and other writes do not wait for it.
#[test]
fn put_streams_without_the_space_lock() {
    let (_srv, a, s) = setup("ps-a@example.org");
    let cell = a.inner.space_cell(&s.id()).unwrap();
    let held = std::rc::Rc::new(std::cell::Cell::new(false));
    let body = data(4, 700_000);
    let src = Probe {
        data: body.clone(),
        off: 0,
        cell: cell.clone(),
        held: held.clone(),
    };
    let n = block_on(s.put(
        "/s.bin",
        PutSource::Reader(Box::new(src)),
        PutOptions::default(),
    ))
    .unwrap();
    let src = Probe {
        data: body.clone(),
        off: 0,
        cell: cell.clone(),
        held: held.clone(),
    };
    block_on(n.write(PutSource::Reader(Box::new(src)), PutOptions::default())).unwrap();
    assert!(
        !held.get(),
        "the host stream was read under the space mutex"
    );
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), body);
}

/// PORT-5: an object chunked before the mutex under an epoch that is no longer the newest
/// when the stage runs is chunked again under the new epoch (its DK and chunking
/// parameters, C-10.1 step 3) from the local `Pending` blobs.
#[test]
fn prechunked_object_is_rechunked_after_an_epoch_change() {
    let (_srv, a, s) = setup("pr-a@example.org");
    let cell = a.inner.space_cell(&s.id()).unwrap();
    let body = data(6, 900_000);
    let pre = block_on(crate::objects::prechunk(
        &a.inner,
        &cell,
        PutSource::Bytes(body.clone()),
        &PutOptions::default(),
        super::Destination::Path("/r.bin"),
        None,
    ))
    .unwrap();
    let crate::objects::Data::Chunked(old, e0, _) = &pre else {
        panic!("chunked")
    };
    let old_ids: Vec<_> = old.order.iter().map(|c| c.0).collect();
    block_on(crate::membership::rotate(
        &a.inner,
        s.id(),
        Vec::new(),
        true,
    ))
    .unwrap();
    let e1 = cell.view().unwrap().state.current_epoch().unwrap();
    assert_eq!(e1, *e0 + 1);
    let node = block_on(s.staged("put /r.bin".into(), async |inner, c, stage| {
        stage
            .put(inner, c, "/r.bin", pre, PutOptions::default())
            .await
    }))
    .unwrap();
    let jobs = block_on(
        a.inner
            .db
            .scan(crate::store::table::PENDING_OBJ, &[], None, usize::MAX),
    )
    .unwrap();
    assert_eq!(jobs.len(), 1);
    let job: crate::store::UploadJob = fsync_proto::from_slice(&jobs[0].1).unwrap();
    assert!(
        job.chunks.iter().all(|c| !old_ids.contains(&c.0)),
        "chunked again under the new epoch's DK"
    );
    for id in &old_ids {
        assert!(
            block_on(a.inner.db.blob_get(crate::host::BlobKind::Pending, &id.0))
                .unwrap()
                .is_none(),
            "old containers deleted"
        );
    }
    block_on(a.flush()).unwrap();
    let n = block_on(s.node_by_id(node)).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), body);
}

/// Spec 7.1 and 9.2: a file manager can hold a snapshot while applying moves,
/// list the trash, restore it, and page through records after a checkpoint.
#[test]
fn directory_by_id() {
    let (_, sync, s) = setup("dir@example.org");
    block_on(async {
        let root = s.node("/").await.unwrap().unwrap();
        let a = root.create_folder("Alpha").await.unwrap();
        let b = a.create_folder("Beta").await.unwrap();
        let data = || PutSource::Bytes(b"test".to_vec());
        let f = root
            .create_file(
                "file",
                data(),
                PutOptions {
                    media_type: Some("text/plain".into()),
                    mtime_ms: Some(42),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(
            root.create_file("file", data(), Default::default())
                .await
                .is_err()
        );
        assert!(root.create_folder("file").await.is_err());
        assert!(f.create_folder("bad").await.is_err());
        assert!(a.relocate(b.id(), "cyclic").await.is_err());
        assert!(f.relocate(root.id(), "Alpha").await.is_err());
        assert!(root.relocate(a.id(), "elsewhere").await.is_err());
        let d = s.directory().await.unwrap();
        let first = d.children(root.id(), None, 1).await.unwrap();
        assert_eq!(first[0].id, a.id());
        f.relocate(b.id(), "text").await.unwrap();
        f.meta()
            .set("starred", MetaValue::Bool(true))
            .await
            .unwrap();
        sync.flush().await.unwrap();
        let page = d
            .children(root.id(), Some(("Alpha", a.id())), 1)
            .await
            .unwrap();
        assert_eq!(page[0].name, "file", "snapshot is stable across a move");
        let dir = s.directory().await.unwrap();
        let e = dir.entry(f.id()).await.unwrap();
        assert_eq!(e.name, "text");
        assert_eq!(e.parent, Some(b.id()));
        assert_eq!(e.size, Some(4));
        assert_eq!(e.media_type.as_deref(), Some("text/plain"));
        assert_eq!(e.mtime_ms, Some(42));
        assert_eq!(e.meta["starred"], MetaValue::Bool(true));
        assert_eq!(dir.children(b.id(), None, 2).await.unwrap(), vec![e]);
        f.delete().await.unwrap();
        sync.flush().await.unwrap();
        s.checkpoint_now().await.unwrap();
        let all = s
            .directory()
            .await
            .unwrap()
            .records(None, 20)
            .await
            .unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all.iter().find(|e| e.deleted).unwrap().id, f.id());
        f.undelete().await.unwrap();
        sync.flush().await.unwrap();
        assert_eq!(
            s.node("/Alpha/Beta/text")
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"test"
        );
    });
}

/// A rename or move started from an older listing changes only what it names.
#[test]
fn relocation_keeps_changes_from_another_device() {
    let email = "mover@example.org";
    let (srv, sync, s) = setup(email);
    let other = crate::testing::flows::second_device(&srv, &sync, email);
    let file = put(&s, "/A/draft", b"text".to_vec());
    block_on(async {
        let b = s.node("/").await.unwrap().unwrap();
        let b = b.create_folder("B").await.unwrap();
        sync.flush().await.unwrap();
        other.flush().await.unwrap();
        let remote = other.space_by_id(s.id()).await.unwrap();
        let remote = remote.node_by_id(file.id()).await.unwrap().unwrap();
        let a = s.node("/A").await.unwrap().unwrap();
        let before = s.verified_info().unwrap().seq;
        file.relocate_with(Some(a.id()), None).await.unwrap();
        sync.flush().await.unwrap();
        assert_eq!(s.verified_info().unwrap().seq, before);
        remote.relocate(b.id(), "draft").await.unwrap();
        other.flush().await.unwrap();
        sync.flush().await.unwrap();
        file.relocate_with(None, Some("final")).await.unwrap();
        assert_eq!(file.path().await.unwrap().as_deref(), Some("/B/final"));
        sync.flush().await.unwrap();
        other.flush().await.unwrap();
        let root = fsync_tree::ROOT;
        remote.relocate_with(Some(root), None).await.unwrap();
        assert_eq!(remote.path().await.unwrap().as_deref(), Some("/final"));
        // Validation still applies to the location the item has now.
        put(&s, "/B/taken", b"other".to_vec());
        assert!(file.relocate_with(None, Some("taken")).await.is_err());
        assert!(b.relocate_with(Some(b.id()), None).await.is_err());
    });
}

#[test]
fn editor_cannot_adopt_a_new_winner_as_its_parent() {
    let (_, sync, s) = setup("writer@example.org");
    let file = put(&s, "/draft", b"old".to_vec());
    block_on(sync.flush()).unwrap();
    let original = block_on(block_on(s.directory()).unwrap().entry(file.id()))
        .unwrap()
        .version
        .unwrap();
    let edit = |text: &[u8]| {
        block_on(file.write_if_current(
            original,
            PutSource::Bytes(text.to_vec()),
            PutOptions::default(),
        ))
    };
    edit(b"new").unwrap();
    assert!(matches!(edit(b"stale"), Err(Error::InvalidArgument(_))));
    block_on(sync.flush()).unwrap();
    assert_eq!(block_on(file.read_all()).unwrap(), b"new");
    assert_eq!(block_on(file.versions()).unwrap().len(), 2);
}

#[test]
fn trash_restore_hidden_grandparent_and_collision() {
    let (_, sync, s) = setup("trash@example.org");
    let f = put(&s, "/F/sub/a.txt", b"original".to_vec());
    let other = put(&s, "/a.txt", b"other".to_vec());
    block_on(async {
        let folder = s.node("/F").await.unwrap().unwrap();
        f.delete().await.unwrap();
        folder.delete().await.unwrap();
        sync.flush().await.unwrap();
        s.checkpoint_now().await.unwrap();
        assert!(matches!(
            f.restore_from_trash().await,
            Err(Error::InvalidArgument(_))
        ));
        assert!(f.kind().await.unwrap().1);
        assert_eq!(other.read_all().await.unwrap(), b"other");
        other.relocate(fsync_tree::ROOT, "other").await.unwrap();
        assert!(f.restore_from_trash().await.unwrap());
        sync.flush().await.unwrap();
        assert_eq!(f.path().await.unwrap().as_deref(), Some("/a.txt"));
        assert_eq!(f.read_all().await.unwrap(), b"original");
        assert!(folder.kind().await.unwrap().1);
        assert!(!folder.restore_from_trash().await.unwrap());
        f.delete().await.unwrap();
        assert!(!f.restore_from_trash().await.unwrap());
        assert_eq!(f.read_all().await.unwrap(), b"original");
    });
}

#[test]
fn trash_restore_as_keeps_replacement_and_relocates_orphan() {
    let (_, sync, s) = setup("recovery@example.org");
    let old = put(&s, "/F/photo.txt", b"original".to_vec());
    block_on(old.delete()).unwrap();
    let replacement = put(&s, "/F/photo.txt", b"replacement".to_vec());
    block_on(async {
        assert!(old.restore_from_trash().await.is_err());
        assert!(old.restore_from_trash_as("bad/name").await.is_err());
        assert!(old.kind().await.unwrap().1);
        assert!(!old.restore_from_trash_as("backup.txt").await.unwrap());
        sync.flush().await.unwrap();
        assert_eq!(old.path().await.unwrap().as_deref(), Some("/F/backup.txt"));
        assert_eq!(old.read_all().await.unwrap(), b"original");
        assert_eq!(replacement.read_all().await.unwrap(), b"replacement");
        old.delete().await.unwrap();
        s.node("/F").await.unwrap().unwrap().delete().await.unwrap();
        assert!(old.restore_from_trash_as("recovered.txt").await.unwrap());
        sync.flush().await.unwrap();
        assert_eq!(old.path().await.unwrap().as_deref(), Some("/recovered.txt"));
        assert_eq!(old.read_all().await.unwrap(), b"original");
    });
}

#[test]
fn trash_restore_promoted_parent() {
    let (_, sync, s) = setup("promotion@example.org");
    let f = put(&s, "/F/a.txt", b"private".to_vec());
    block_on(async {
        let folder = s.node("/F").await.unwrap().unwrap();
        f.delete().await.unwrap();
        sync.flush().await.unwrap();
        let child = folder.share_target().await.unwrap();
        assert!(f.restore_from_trash().await.unwrap());
        sync.flush().await.unwrap();
        assert_eq!(f.path().await.unwrap().as_deref(), Some("/a.txt"));
        assert_eq!(f.read_all().await.unwrap(), b"private");
        assert_eq!(
            s.directory()
                .await
                .unwrap()
                .children(fsync_tree::ROOT, None, 10)
                .await
                .unwrap()
                .iter()
                .find(|e| e.name == "F")
                .unwrap()
                .mount,
            Some(child)
        );
    });
}

#[test]
fn trash_restore_missing_history_keeps_item_deleted() {
    let (_, sync, s) = setup("history@example.org");
    let f = put(&s, "/F/a.txt", b"original".to_vec());
    block_on(async {
        sync.flush().await.unwrap();
        let v = f.versions().await.unwrap()[0].id;
        f.delete().await.unwrap();
        s.node("/F").await.unwrap().unwrap().delete().await.unwrap();
        sync.flush().await.unwrap();
        s.checkpoint_now().await.unwrap();
        // Simulate a replica without the pre-checkpoint content record.
        let mut batch = crate::host::WriteBatch::default();
        batch.delete(
            crate::store::table::VERSION_IDX,
            crate::store::version_idx_key(&s.id(), &v),
        );
        sync.inner.db.commit(batch).await.unwrap();
        assert!(matches!(
            f.restore_from_trash().await,
            Err(Error::VersionGone)
        ));
        sync.flush().await.unwrap();
        let entry = s.directory().await.unwrap().entry(f.id()).await.unwrap();
        assert!(entry.deleted);
        assert_ne!(entry.parent, Some(fsync_tree::ROOT));
    });
}

#[test]
fn trash_restore_folder_and_mount() {
    let (_, sync, s) = setup("mount-trash@example.org");
    let file = put(&s, "/F/sub/file", b"contents".to_vec());
    block_on(async {
        let parent = s.node("/F").await.unwrap().unwrap();
        let sub = s.node("/F/sub").await.unwrap().unwrap();
        let shared = parent.create_folder("shared").await.unwrap();
        let child = shared.share_target().await.unwrap();
        let listing = s
            .directory()
            .await
            .unwrap()
            .children(parent.id(), None, 10)
            .await
            .unwrap();
        let id = listing.iter().find(|e| e.mount == Some(child)).unwrap().id;
        let mount = s.node_by_id(id).await.unwrap().unwrap();
        mount.delete().await.unwrap();
        sub.delete().await.unwrap();
        parent.delete().await.unwrap();
        assert!(mount.restore_from_trash().await.unwrap());
        assert!(sub.restore_from_trash().await.unwrap());
        sync.flush().await.unwrap();
        assert_eq!(mount.path().await.unwrap().as_deref(), Some("/shared"));
        assert_eq!(
            s.directory().await.unwrap().entry(id).await.unwrap().mount,
            Some(child)
        );
        assert_eq!(file.path().await.unwrap().as_deref(), Some("/sub/file"));
        assert_eq!(file.read_all().await.unwrap(), b"contents");
    });
}

#[test]
fn verified_reads_survive_cache_quota() {
    use crate::host::{BlobKind, LocalStore, StoreError};
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("cache@example.org"));
    let a = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    let small = put(&s, "/small", b"hello".to_vec());
    let bytes = data(5, 1_500_000);
    let big = put(&s, "/big", bytes.clone());
    block_on(a.flush()).unwrap();
    for id in block_on(store.blob_list(BlobKind::Cache)).unwrap() {
        block_on(store.blob_delete(BlobKind::Cache, &id)).unwrap();
        a.inner.cache_lru.borrow_mut().remove(&id);
    }
    put(&s, "/pending", data(6, 100_000));
    let pending = block_on(store.blob_list(BlobKind::Pending)).unwrap();
    assert!(!pending.is_empty());
    block_on(super::cache::put(&a.inner, &[42; 32], &[1])).unwrap();
    store
        .cache_put_error
        .replace(Some(StoreError::QuotaExceeded));
    assert_eq!(block_on(small.read_all()).unwrap(), b"hello");
    assert!(
        block_on(store.blob_list(BlobKind::Cache))
            .unwrap()
            .is_empty()
    );
    assert_eq!(block_on(big.read_all()).unwrap(), bytes);
    assert_eq!(
        block_on(store.blob_list(BlobKind::Pending)).unwrap(),
        pending
    );
    assert!(matches!(
        block_on(super::cache::put(&a.inner, &[42; 32], &[1])),
        Err(Error::Store(StoreError::QuotaExceeded))
    ));
    // A quota failure after blob_put must not strand untracked ciphertext.
    store.cache_put_error.replace(None);
    store.commit_quota.set(true);
    assert_eq!(block_on(small.read_all()).unwrap(), b"hello");
    assert!(
        block_on(store.blob_list(BlobKind::Cache))
            .unwrap()
            .is_empty()
    );
    store.commit_quota.set(false);
    for err in [
        StoreError::Corrupt("bad row".into()),
        StoreError::Io("other".into()),
    ] {
        store.cache_put_error.replace(Some(err.clone()));
        assert!(matches!(block_on(small.read_all()), Err(Error::Store(e)) if e == err));
    }
}

#[test]
fn concurrent_cache_writes_share_commits_and_survive_cancellation() {
    use crate::host::{BlobKind, LocalStore};
    use futures::poll;
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone());
    let sync = block_on(Sync::open(crate::testing::config("cache"), host)).unwrap();
    let put = |n: u8| {
        let inner = &sync.inner;
        async move { super::cache::put_optional(inner, &[n; 32], &[n; 64]).await }
    };
    block_on(async {
        store.stall_cache.set(true);
        let mut first = Box::pin(put(1));
        let mut cancelled = Box::pin(put(2));
        let mut second = Box::pin(put(3));
        let mut third = Box::pin(put(4));
        let mut duplicate = Box::pin(put(3));
        for task in [
            &mut first,
            &mut cancelled,
            &mut second,
            &mut third,
            &mut duplicate,
        ] {
            assert!(poll!(task).is_pending());
        }
        drop(cancelled);
        drop(first);
        store.stall_cache.set(false);
        second.await.unwrap();
        third.await.unwrap();
        duplicate.await.unwrap();
        assert_eq!(*store.cache_groups.borrow(), [1, 2]);
        assert_eq!(sync.inner.cache_lru.borrow().total(), 128);

        store.stall_cache.set(true);
        let mut first = Box::pin(put(5));
        let mut leader = Box::pin(put(6));
        let mut next = Box::pin(put(7));
        for task in [&mut first, &mut leader, &mut next] {
            assert!(poll!(task).is_pending());
        }
        drop(first);
        assert!(poll!(&mut leader).is_pending());
        drop(leader); // The queue was drained but the commit did not finish.
        store.stall_cache.set(false);
        next.await.unwrap();
        assert_eq!(*store.cache_groups.borrow(), [1, 2, 1, 2, 1]);
        for n in 1..=7 {
            let entry = store.blob_get(BlobKind::Cache, &[n; 32]).await.unwrap();
            assert_eq!(entry, matches!(n, 3 | 4 | 7).then_some(vec![n; 64]));
        }

        store.cache_groups.borrow_mut().clear();
        store.stall_cache.set(true);
        let mut active = Box::pin(put(8));
        assert!(poll!(&mut active).is_pending());
        let mut batch = Box::pin(futures::future::try_join_all((9..33).map(put)));
        assert!(poll!(&mut batch).is_pending());
        drop(active);
        store.stall_cache.set(false);
        batch.await.unwrap();
        assert_eq!(*store.cache_groups.borrow(), [1, 24]);
    });
}

#[test]
fn grouped_cache_writes_do_not_strand_partial_groups_on_quota() {
    use crate::host::{BlobKind, BlobWrite, LocalStore};
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone());
    let sync = block_on(Sync::open(crate::testing::config("cache"), host)).unwrap();
    let group = [
        BlobWrite {
            id: &[1; 32],
            bytes: b"first",
        },
        BlobWrite {
            id: &[2; 32],
            bytes: b"second",
        },
        BlobWrite {
            id: &[3; 32],
            bytes: b"third",
        },
    ];
    let apply = || block_on(super::cache::put_optional_group(&sync.inner, &group)).unwrap();
    // Never lose a durable pending copy of the same content.
    block_on(store.blob_put(BlobKind::Pending, group[0].id, group[0].bytes)).unwrap();
    store.cache_full_at.set(Some(*group[1].id));
    apply();
    assert!(
        block_on(store.blob_list(BlobKind::Cache))
            .unwrap()
            .is_empty()
    );
    assert_eq!(sync.inner.cache_lru.borrow().total(), 0);
    store.cache_full_at.set(None);
    store.commit_quota.set(true);
    apply();
    assert!(
        block_on(store.blob_list(BlobKind::Cache))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        block_on(store.blob_list(BlobKind::Pending)).unwrap(),
        vec![[1; 32]]
    );
    store.commit_quota.set(false);
    apply();
    apply();
    assert_eq!(sync.inner.cache_lru.borrow().total(), 16);
    assert_eq!(block_on(store.blob_list(BlobKind::Cache)).unwrap().len(), 3);
    for blob in group {
        assert_eq!(
            block_on(super::cache::get(&sync.inner, blob.id))
                .unwrap()
                .as_deref(),
            Some(blob.bytes)
        );
    }
}

#[test]
fn acknowledged_upload_survives_cache_quota() {
    use crate::host::{BlobKind, LocalStore, StoreError};
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone()).with_id_tokens(
        crate::testing::TestIdTokens::new("upload-cache@example.org"),
    );
    let a = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    let bytes = data(7, 100_000);
    let file = put(&s, "/file", bytes.clone());
    let pending = block_on(store.blob_list(BlobKind::Pending)).unwrap();
    assert!(!pending.is_empty());
    store
        .cache_put_error
        .replace(Some(StoreError::QuotaExceeded));

    // Simulate an earlier acknowledgement sharing chunks with the queued job.
    let shared: Vec<_> = block_on(super::upload::pending_referenced_set(&a.inner))
        .unwrap()
        .into_iter()
        .collect();
    assert!(!shared.is_empty());
    let copies = shared.iter().map(|c| (*c, true)).collect::<Vec<_>>();
    block_on(super::upload::pending_to_cache(&a.inner, &copies)).unwrap();
    assert_eq!(
        block_on(store.blob_list(BlobKind::Pending)).unwrap(),
        pending
    );

    block_on(a.flush()).unwrap();
    assert!(
        block_on(store.blob_list(BlobKind::Pending))
            .unwrap()
            .is_empty()
    );
    assert!(
        block_on(store.blob_list(BlobKind::Cache))
            .unwrap()
            .is_empty()
    );
    assert_eq!(block_on(file.read_all()).unwrap(), bytes);
}

#[test]
fn acknowledged_upload_publishes_receipt_even_after_cache_io_failure() {
    use crate::host::{BlobKind, LocalStore, StoreError};
    let srv = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(srv.clone(), store.clone(), srv.clock.clone()).with_id_tokens(
        crate::testing::TestIdTokens::new("receipt-cache@example.org"),
    );
    let a = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    let mut events = a.events();
    let file = put(&s, "/file", data(7, 100_000));
    let id = block_on(s.pending()).unwrap()[0].intent;
    store
        .cache_put_error
        .replace(Some(StoreError::Io("failed cache write".into())));
    assert!(matches!(
        block_on(a.flush()),
        Err(Error::Store(StoreError::Io(_)))
    ));
    assert_eq!(a.status().pending_batches, 0);
    assert_eq!(a.status().pending_bytes, 0);
    assert!(
        block_on(store.blob_list(BlobKind::Pending))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        std::iter::from_fn(|| events.try_next())
            .filter(|ev| matches!(ev, Event::WriteCommitted{intent, ..} if *intent == id))
            .count(),
        1
    );
    store.cache_put_error.replace(None);
    assert_eq!(block_on(file.read_all()).unwrap(), data(7, 100_000));
}

#[test]
fn small_siblings_share_one_put_and_keep_individual_manifests() {
    let (srv, sync, space) = setup("selection@example.org");
    let parent = block_on(space.node("/")).unwrap().unwrap();
    let mut sources = Vec::new();
    let mut expected = Vec::new();
    for i in 0..24 {
        let name = format!("item-{i}.bin");
        // Duplicate some content. Include both inline and external chunks.
        let body = data(i / 2, if i == 0 { 0 } else { 64_000 });
        sources.push((
            name.clone(),
            PutSource::Bytes(body.clone()),
            PutOptions::default(),
        ));
        expected.push((name, body));
    }
    let nodes = block_on(parent.create_files(sources)).unwrap();
    let pending = block_on(space.pending()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].staged_files, 24);
    assert_eq!(
        block_on(sync.export_pending_files(space.id(), pending[0].intent)).unwrap(),
        expected
    );
    for (node, (name, body)) in nodes.iter().zip(&expected) {
        assert_eq!(block_on(node.path()).unwrap(), Some(format!("/{name}")));
        assert_eq!(&block_on(node.read_all()).unwrap(), body);
    }
    let offset = srv.state.borrow().log.len();
    block_on(sync.flush()).unwrap();
    assert_eq!(sync.status().pending_bytes, 0);
    assert!(block_on(space.pending()).unwrap().is_empty());
    {
        let state = srv.state.borrow();
        let requests = &state.log[offset..];
        assert_eq!(
            requests
                .iter()
                .filter(|(m, p)| *m == crate::host::Method::Put && p.ends_with("/chunks"))
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(_, p)| p.ends_with("/edges"))
                .count(),
            24
        );
    }
    let peer = crate::testing::flows::second_device(&srv, &sync, "selection@example.org");
    let other = block_on(peer.space("files")).unwrap();
    for (name, body) in expected {
        let node = block_on(other.node(&format!("/{name}"))).unwrap().unwrap();
        assert_eq!(block_on(node.read_all()).unwrap(), body);
    }
}

fn selected(name: &str, bytes: Vec<u8>) -> (String, PutSource, PutOptions) {
    (
        name.to_owned(),
        PutSource::Bytes(bytes),
        PutOptions::default(),
    )
}

#[test]
fn grouped_edges_replay_after_lost_or_incomplete_acknowledgements() {
    let srv = server();
    srv.state.borrow_mut().edge_batch = Some(24);
    let email = "group-replay@example.org";
    let sync = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let offset = srv.state.borrow().log.len();
    let files = (0..24)
        .map(|i| selected(&format!("/{i}"), data(i, 4096)))
        .collect();
    block_on(space.put_many(files)).unwrap();
    srv.set_break_after(|req| req.url.ends_with("/manifests/edges"));
    let _ = block_on(space.flush());
    assert_eq!(block_on(space.pending()).unwrap().len(), 1);
    assert!(sync.status().pending_bytes > 0);
    let used = srv.state.borrow().used_bytes;
    srv.set_break_after(|_| false);
    srv.set_tamper(|req, resp| {
        if req.url.ends_with("/manifests/edges") {
            let mut ack: fsync_proto::api::EdgeBatchResult =
                serde_json::from_slice(&resp.body).unwrap();
            ack.items.pop();
            resp.body = serde_json::to_vec(&ack).unwrap();
        }
    });
    let _ = block_on(space.flush());
    assert_eq!(block_on(space.pending()).unwrap().len(), 1);
    assert!(sync.status().pending_bytes > 0);
    srv.clear_tamper();
    block_on(sync.retry_blocked()).unwrap();
    block_on(sync.flush()).unwrap();
    assert_eq!(sync.status().pending_bytes, 0);
    assert!(block_on(space.pending()).unwrap().is_empty());
    {
        let state = srv.state.borrow();
        assert_eq!(state.used_bytes, used);
        let edges = state.log[offset..]
            .iter()
            .filter(|(_, p)| p.ends_with("/edges"))
            .collect::<Vec<_>>();
        assert!(edges.len() >= 3);
        assert!(edges.iter().all(|(_, p)| p.ends_with("/manifests/edges")));
    }
    let peer = crate::testing::flows::second_device(&srv, &sync, email);
    let other = block_on(peer.space("files")).unwrap();
    for i in 0..24 {
        let node = block_on(other.node(&format!("/{i}"))).unwrap().unwrap();
        assert_eq!(block_on(node.read_all()).unwrap(), data(i, 4096));
    }
}

#[test]
fn grouped_edges_recover_with_individual_requests() {
    for missing_chunk in [true, false] {
        let srv = server();
        srv.state.borrow_mut().edge_batch = Some(24);
        let sync = open(
            &srv,
            &MemoryStore::new(),
            "group-retry@example.org",
            "laptop",
        );
        signed_up(&sync);
        let space = block_on(sync.create_space("files")).unwrap();
        block_on(sync.flush()).unwrap();
        let offset = srv.state.borrow().log.len();
        let files = (0..3)
            .map(|i| selected(&format!("/{i}"), data(i, 64_000)))
            .collect();
        block_on(space.put_many(files)).unwrap();
        let other = srv.clone();
        srv.set_intercept(move |req| {
            if req.url.ends_with("/manifests/edges") {
                if missing_chunk {
                    let batch: fsync_proto::api::EdgeBatch =
                        serde_json::from_slice(&req.body).unwrap();
                    other.drop_chunk(&fsync_proto::ids::ChunkId(batch.items[1].manifest_id.0));
                } else {
                    other.state.borrow_mut().edge_batch = None;
                }
            }
            None
        });
        block_on(space.flush()).unwrap();
        srv.set_intercept(|_| None);
        assert!(block_on(space.pending()).unwrap().is_empty());
        let state = srv.state.borrow();
        let paths = &state.log[offset..];
        assert_eq!(
            paths
                .iter()
                .filter(|(_, p)| p.ends_with("/manifests/edges"))
                .count(),
            1
        );
        assert!(paths.iter().filter(|(_, p)| p.ends_with("/edges")).count() >= 4);
    }
}

#[test]
fn upload_progress_commits_once_per_window_and_counts_the_tail() {
    let server = server();
    let store = crate::testing::CountingStore::default();
    let host = crate::Host::new(server.clone(), store.clone(), server.clock.clone())
        .with_stream_window(8)
        .with_id_tokens(crate::testing::TestIdTokens::new(
            "grouped-progress@example.org",
        ));
    let sync = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    let files = (0..19)
        .map(|i| selected(&format!("/files/{i}"), data(i, 4_096)))
        .collect();
    block_on(space.put_many(files)).unwrap();
    assert!(sync.status().pending_bytes >= 19 * 4_096);
    store.pending_updates.borrow_mut().clear();
    block_on(space.flush()).unwrap();
    assert_eq!(*store.pending_updates.borrow(), [8, 8, 3]);
    assert_eq!(sync.status().pending_bytes, 0);
    assert!(block_on(space.pending()).unwrap().is_empty());
}

#[test]
fn put_many_is_one_ordered_atomic_upsert_with_shared_requests() {
    let (server, sync, space) = setup("many@example.org");
    let existing = put(&space, "/music/0", vec![0]);
    block_on(sync.flush()).unwrap();
    let files: Vec<_> = (0..24)
        .map(|i| selected(&format!("/music/{i}"), data(i, 64_000)))
        .collect();
    let nodes = block_on(space.put_many(files)).unwrap();
    assert_eq!(nodes.len(), 24);
    assert_eq!(nodes[0].id(), existing.id());
    for (index, node) in nodes.iter().enumerate() {
        assert_eq!(
            block_on(node.path()).unwrap(),
            Some(format!("/music/{index}"))
        );
    }
    assert_eq!(block_on(space.pending()).unwrap().len(), 1);
    let start = server.state.borrow().log.len();
    block_on(sync.flush()).unwrap();
    let puts = server.state.borrow().log[start..]
        .iter()
        .filter(|(m, p)| *m == crate::Method::Put && p.ends_with("/chunks"))
        .count();
    assert_eq!(puts, 1);
    let other = crate::testing::flows::second_device(&server, &sync, "many@example.org");
    let copy = block_on(other.space("files")).unwrap();
    for i in 0..24 {
        let n = block_on(copy.node(&format!("/music/{i}")))
            .unwrap()
            .unwrap();
        assert_eq!(block_on(n.read_all()).unwrap(), data(i, 64_000));
    }
    assert!(block_on(space.put_many(Vec::new())).unwrap().is_empty());
    for second in ["/music/0", "/music/0/invalid", "relative"] {
        assert!(
            block_on(space.put_many(vec![
                selected("/music/0", vec![1]),
                selected(second, vec![2])
            ]))
            .is_err()
        );
        assert_eq!(block_on(existing.read_all()).unwrap(), data(0, 64_000));
        assert!(block_on(space.pending()).unwrap().is_empty());
    }
}

#[test]
fn a_partial_selection_never_overwrites_an_intervening_create() {
    let (_, _, space) = setup("interleave@example.org");
    let parent = block_on(space.node("/")).unwrap().unwrap();
    assert!(
        block_on(parent.create_files(vec![selected("a", vec![1]), selected("a", vec![2])]))
            .is_err()
    );
    assert!(block_on(space.pending()).unwrap().is_empty());
    struct DuringRead(Option<crate::Node>);
    impl ByteSource for DuringRead {
        fn read<'a>(
            &'a mut self,
            _: &'a mut [u8],
        ) -> crate::LocalFuture<'a, Result<usize, HostError>> {
            Box::pin(async move {
                let Some(parent) = self.0.take() else {
                    return Err(HostError::Cancelled);
                };
                parent
                    .create_file("b", PutSource::Bytes(vec![3]), PutOptions::default())
                    .await
                    .unwrap();
                Ok(0)
            })
        }
    }
    for concurrent in [None, Some(parent.clone())] {
        let read = PutSource::Reader(Box::new(DuringRead(concurrent)));
        assert!(
            block_on(parent.create_files(vec![
                selected("a", vec![1]),
                ("b".to_owned(), read, PutOptions::default()),
            ]))
            .is_err()
        );
        assert!(block_on(space.node("/a")).unwrap().is_none());
    }
    let winner = block_on(space.node("/b")).unwrap().unwrap();
    assert_eq!(block_on(winner.read_all()).unwrap(), vec![3]);
    assert_eq!(block_on(space.pending()).unwrap().len(), 1);
}

#[test]
fn grouped_jobs_recover_from_quota_and_missing_edges_or_cancel_together() {
    let (srv, sync, space) = setup("group-retry@example.org");
    let root = block_on(space.node("/")).unwrap().unwrap();
    let inputs = || {
        vec![
            selected("a", data(3, 50_000)),
            selected("b", data(4, 60_000)),
        ]
    };
    block_on(root.create_files(inputs())).unwrap();
    let pending = block_on(space.pending()).unwrap();
    block_on(space.cancel_pending(pending[0].intent)).unwrap();
    assert!(block_on(space.list("/")).unwrap().is_empty());
    assert_eq!(sync.status().pending_bytes, 0);
    let nodes = block_on(root.create_files(inputs())).unwrap();
    srv.set_quota(Some(0));
    block_on(sync.flush()).unwrap();
    let blocked = block_on(space.pending()).unwrap();
    assert_eq!(
        blocked[0].blocked,
        Some(fsync_proto::ErrorCode::QuotaExceeded)
    );
    assert_eq!(
        block_on(sync.export_pending_files(space.id(), blocked[0].intent))
            .unwrap()
            .len(),
        2
    );
    srv.set_quota(None);
    let dropped = std::rc::Rc::new(std::cell::Cell::new(false));
    let hit = dropped.clone();
    let other = srv.clone();
    srv.set_intercept(move |req| {
        if req.url.contains("/edges") && !hit.replace(true) {
            let ids: Vec<_> = other.state.borrow().chunks.keys().copied().collect();
            for id in ids {
                other.drop_chunk(&id);
            }
        }
        None
    });
    block_on(sync.retry_blocked()).unwrap();
    block_on(sync.flush()).unwrap();
    assert!(dropped.get());
    assert!(block_on(space.pending()).unwrap().is_empty());
    assert_eq!(sync.status().pending_bytes, 0);
    for node in nodes {
        assert!(block_on(node.versions()).unwrap()[0].seq.is_some());
    }
}

#[test]
fn managed_modes_share_a_replica_and_plaintext_is_an_explicit_choice() {
    use crate::Confidentiality::{E2ee, Plaintext};
    let (srv, a, encrypted) = setup("modes@example.org");
    let clear = block_on(a.space_with_confidentiality("Media", Plaintext)).unwrap();
    assert_eq!(clear.confidentiality().unwrap(), Plaintext);
    assert_eq!(encrypted.confidentiality().unwrap(), E2ee);
    assert!(block_on(a.space("Media")).is_err());
    assert!(block_on(a.space_with_confidentiality("files", Plaintext)).is_err());
    const NAME: &str = "reports-for-2026.txt";
    const MARK: &[u8] = b"readable data in an operator-managed space";
    let bytes = MARK.repeat(100000);
    let contains = |b: &[u8], needle: &[u8]| b.windows(needle.len()).any(|s| s == needle);
    let path = format!("/{NAME}");
    let secret = put(&encrypted, &path, bytes.clone());
    block_on(a.flush()).unwrap();
    assert!(
        srv.state
            .borrow()
            .chunks
            .values()
            .all(|v| !contains(v, MARK))
    );
    let named = |s: &Space| {
        (0..srv.log_len(&s.id())).any(|i| contains(&srv.log_bytes(&s.id(), i), NAME.as_bytes()))
    };
    assert!(!named(&encrypted));
    let shared = put(&clear, &path, bytes.clone());
    put(&clear, "/same.txt", bytes.clone());
    put(&clear, "/empty.txt", Vec::new());
    assert!(block_on(shared.read_all()).unwrap() == bytes);
    block_on(a.flush()).unwrap();
    assert!(named(&clear));
    assert!(
        srv.state
            .borrow()
            .chunks
            .values()
            .any(|v| contains(v, MARK))
    );
    let b = crate::testing::flows::second_device(&srv, &a, "modes@example.org");
    assert!(block_on(b.space("Media")).is_err());
    for (name, mode, id) in [
        ("files", E2ee, secret.id()),
        ("Media", Plaintext, shared.id()),
    ] {
        let chosen = block_on(b.space_with_confidentiality(name, mode)).unwrap();
        assert_eq!(chosen.verified_info().unwrap().confidentiality, Some(mode));
        let n = block_on(chosen.node(&path)).unwrap().unwrap();
        assert_eq!(n.id(), id);
        for (x, y) in [(0, 1), (65532, 65546), (1289001, 1289030), (65000, 2600000)] {
            let mut range = n.read(Some((x, y)));
            assert!(block_on(range.read_to_end()).unwrap() == bytes[x as usize..y as usize]);
        }
        assert!(block_on(n.read_all()).unwrap() == bytes);
    }
}

/// An importer can check the exact transfer before any chunk is sent.
/// Repeated chunks and data already held by the server do not count twice.
#[test]
fn upload_preflight_counts_only_new_chunks_and_can_refuse_and_retry() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    let srv = server();
    let accepted = Rc::new(Cell::new(false));
    let calls = Rc::new(RefCell::new(Vec::new()));
    let observations = Rc::clone(&calls);
    let allow = Rc::clone(&accepted);
    let host = crate::Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("preflight@example.org"))
        .with_upload_preflight(move |space, bytes| {
            observations.borrow_mut().push((space, bytes));
            let ok = allow.get();
            async move {
                ok.then_some(()).ok_or_else(|| {
                    crate::Problem::new(crate::ProtoErrorCode::QuotaExceeded, "over quota")
                })
            }
        });
    let sync = block_on(Sync::open(crate::testing::config("laptop"), host)).unwrap();
    signed_up(&sync);
    let space = block_on(sync.create_space("files")).unwrap();
    block_on(sync.flush()).unwrap();
    sync.inner.set_online(true);
    let root = block_on(space.node("/")).unwrap().unwrap();
    let stored = || {
        srv.state
            .borrow()
            .chunks
            .values()
            .map(|v| v.len() as u64)
            .sum::<u64>()
    };

    let before = stored();
    let input = data(192, 15 << 20);
    block_on(sync.with_transfers(root.create_file_streaming(
        "large.bin",
        PutSource::Bytes(input.clone()),
        PutOptions::default(),
    )))
    .unwrap();
    assert_eq!(stored(), before);
    assert!(calls.borrow().is_empty());
    block_on(sync.flush()).unwrap();
    assert_eq!(stored(), before);
    assert_eq!(calls.borrow().len(), 1);
    assert_eq!(
        block_on(space.pending()).unwrap()[0].blocked,
        Some(crate::ProtoErrorCode::QuotaExceeded)
    );

    accepted.set(true);
    block_on(sync.retry_blocked()).unwrap();
    block_on(sync.flush()).unwrap();
    let amount = stored() - before;
    assert!(amount > input.len() as u64);
    assert_eq!(&*calls.borrow(), &[(space.id(), amount); 2]);

    calls.borrow_mut().clear();
    let before = stored();
    let mut changed = input;
    changed[77] ^= 1;
    put(&space, "/second.bin", changed);
    block_on(sync.flush()).unwrap();
    assert_eq!(&*calls.borrow(), &[(space.id(), stored() - before)]);
    assert!(stored() - before < amount);

    calls.borrow_mut().clear();
    let before = stored();
    let group = ["a", "b", "c"].map(|name| {
        (
            name.to_string(),
            PutSource::Bytes(data(9, 300_000)),
            PutOptions::default(),
        )
    });
    block_on(root.create_files(group.into())).unwrap();
    block_on(sync.flush()).unwrap();
    assert_eq!(&*calls.borrow(), &[(space.id(), stored() - before)]);
}
