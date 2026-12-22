//! Wasm smoke tests (client.md C-21), run under node with `wasm-bindgen-test`.

use std::collections::HashMap;
use std::sync::Arc;

use fsync_chunk::{
    Content, Manifest, ObjectWriter, SpaceChunking, edge_list, edges_hash, open_data_chunk,
};
use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::{DedupKey, FileKey, MasterKey};
use fsync_crypto::wrap::{KemWrapAd, kem_unwrap, kem_wrap};
use wasm_bindgen_test::wasm_bindgen_test;

use crate::host::{LocalStore, TableId, WriteBatch};
use crate::store::memory::MemoryStore;

/// W-1: device keygen, signatures, KEM wraps, AEAD, master key text, getrandom.
#[wasm_bindgen_test]
fn crypto_roundtrip() {
    let (_, d) = DeviceKeys::generate().unwrap();
    let sig = d.sig.sign("fsync batch v1", &[b"x"]).unwrap();
    d.sig
        .public_key()
        .verify("fsync batch v1", &[b"x"], &sig)
        .unwrap();
    let k = KemKeyPair::generate().unwrap();
    let ad = KemWrapAd::AccountKeyToMaster {
        account_id: [1; 32],
        key_id: [2; 32],
        generation: 0,
    };
    let w = kem_wrap(k.public_key(), &[7; 32], &ad).unwrap();
    assert_eq!(*kem_unwrap(&k, &w, &ad).unwrap(), [7; 32]);
    let mk = MasterKey::generate().unwrap();
    let t = mk.to_display_string();
    assert!(MasterKey::parse(&t).unwrap().ct_eq(&mk));
}

/// W-2: a 3 MiB object through the object writer, opened back and checked.
#[wasm_bindgen_test]
fn chunk_object_roundtrip() {
    let mut data = vec![0u8; 3 << 20];
    fsync_crypto::hash::kdf_xof(&[9; 32], "fsync chunk v1", &[b"w2"], &mut data);
    let chunking: Arc<SpaceChunking> = SpaceChunking::new(&DedupKey::from_bytes([3; 32]));
    let fk = FileKey::from_bytes([4; 32]);
    let mut w = ObjectWriter::new(chunking, fk.clone());
    let mut blobs = HashMap::new();
    let mut off = 0;
    while off < data.len() {
        let p = w.write(&data[off..]).unwrap();
        off += p.consumed;
        for s in p.sealed {
            blobs.insert(s.id, s.container);
        }
    }
    let f = w.finish(None).unwrap();
    for s in f.sealed {
        blobs.insert(s.id, s.container);
    }
    let root = Manifest::open_root(
        &fk,
        &f.manifest_id,
        &blobs[&fsync_proto::ids::ChunkId(f.manifest_id.0)],
    )
    .unwrap();
    let mut out = Vec::new();
    match &root.content {
        Content::Chunks(refs) => {
            for r in refs {
                out.extend(open_data_chunk(r, &blobs[&r.id]).unwrap());
            }
        }
        _ => panic!("expected data chunks"),
    }
    assert_eq!(out, data);
    assert_eq!(edges_hash(&edge_list(&root, &[]).unwrap()), f.edges_hash);
}

/// W-3: MemoryStore commit atomicity, scan ranges, DeleteRange, blobs.
#[wasm_bindgen_test]
async fn memory_store_semantics() {
    let s = MemoryStore::new();
    let mut b = WriteBatch::default();
    for i in 0u8..5 {
        b.put(TableId(1), vec![i], vec![i]);
    }
    s.commit(b).await.unwrap();
    let mut b = WriteBatch::default();
    b.delete_range(TableId(1), vec![1], vec![3]);
    s.commit(b).await.unwrap();
    assert_eq!(s.scan(TableId(1), &[], None, 10).await.unwrap().len(), 3);
    s.fail_next_commit();
    let mut b = WriteBatch::default();
    b.put(TableId(1), vec![9], vec![9]);
    assert!(s.commit(b).await.is_err());
    assert_eq!(s.get(TableId(1), &[9]).await.unwrap(), None);
    s.blob_put(crate::host::BlobKind::Cache, &[1; 32], b"x")
        .await
        .unwrap();
    assert_eq!(
        s.blob_get(crate::host::BlobKind::Cache, &[1; 32])
            .await
            .unwrap(),
        Some(b"x".to_vec())
    );
}

/// W-4: offline account, space, batch build/sign/verify/apply, listing, metadata, the
/// object read back, and the three negative cases (client.md C-21).
#[wasm_bindgen_test]
async fn offline_space_build_and_verify() {
    crate::testing::smoke::offline_space(3 << 20).await;
}

/// W-5: the client test vectors reproduce on wasm.
#[wasm_bindgen_test]
fn client_vectors() {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("../../../testvectors/client.json")).unwrap();
    crate::vectors::check(&v).unwrap();
}

/// Signs up and confirms the master key (C-18.1, C-6.8) without blocking.
async fn signed_up(s: &crate::Sync) {
    s.sign_up().await.unwrap();
    let c = s.master_key_ceremony().unwrap();
    let groups: Vec<String> = crate::account::master_groups(&c.text)
        .iter()
        .map(|x| x.to_string())
        .collect();
    let answers: Vec<(u8, String)> = c
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].clone()))
        .collect();
    s.confirm_master_key(&answers).await.unwrap();
}

/// A host stream of `data` in 64 KiB reads.
struct Src(Vec<u8>, usize);

impl crate::ByteSource for Src {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> futures::future::LocalBoxFuture<'a, Result<usize, crate::HostError>> {
        Box::pin(async move {
            let n = buf.len().min(65_536).min(self.0.len() - self.1);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        })
    }
}

fn open_device(
    srv: &crate::testing::fake::FakeServer,
    email: &str,
    label: &str,
) -> crate::LocalBoxFuture<'static, crate::Sync> {
    let host = crate::Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new(email));
    let cfg = crate::testing::config(label);
    Box::pin(async move { crate::Sync::open(cfg, host).await.unwrap() })
}

/// W-6: the public client path on wasm against the in-memory fake server: `Host::new` and
/// the Dyn* erasure, `Sync::open`, sign-up with request MACs, a space, a streamed
/// multi-chunk `put` through the outbox and uploads, `flush`, a second device enrolled with
/// the primary key, and whole and ranged reads through `chunks/read` (PORT-1).
#[wasm_bindgen_test]
async fn public_path_against_fake_server() {
    use crate::account::{EnrollmentOutcome, KeyChoice};
    let srv = crate::testing::flows::server();
    let a = open_device(&srv, "w6@example.org", "laptop").await;
    signed_up(&a).await;
    let s = a.create_space("files").await.unwrap();
    let mut body = vec![0u8; 2_500_000];
    fsync_crypto::hash::kdf_xof(&[6; 32], "fsync chunk v1", &[b"w6"], &mut body);
    s.put(
        "/docs/big.bin",
        crate::PutSource::Reader(Box::new(Src(body.clone(), 0))),
        crate::PutOptions::default(),
    )
    .await
    .unwrap();
    a.flush().await.unwrap();
    assert!(s.pending().await.unwrap().is_empty());
    let b = open_device(&srv, "w6@example.org", "phone").await;
    let pe = b.request_enrollment(KeyChoice::Primary).await.unwrap();
    a.devices()
        .approve(&pe.enrollment_id, KeyChoice::Primary)
        .await
        .unwrap();
    assert!(matches!(
        b.await_enrollment().await.unwrap(),
        EnrollmentOutcome::Approved { .. }
    ));
    b.flush().await.unwrap();
    let bs = b.space_by_id(s.id()).await.unwrap();
    let n = bs.node("/docs/big.bin").await.unwrap().unwrap();
    assert_eq!(n.read_all().await.unwrap(), body);
    let mut r = n.read(Some((1_000_000, 1_000_100)));
    assert_eq!(r.read_to_end().await.unwrap(), body[1_000_000..1_000_100]);
    assert_eq!(
        crate::config::READ_GROUP_MAX,
        8 << 20,
        "the wasm read budget"
    );
}

/// W-7: `Sync::run()` driven next to API work with `futures::future::select` (its
/// `Clock::sleep_ms` waits are the host's), then `shutdown()` ends it.
#[wasm_bindgen_test]
async fn run_alongside_api_then_shutdown() {
    use futures::future::{Either, select};
    let srv = crate::testing::flows::server();
    let a = open_device(&srv, "w7@example.org", "laptop").await;
    signed_up(&a).await;
    let s = a.create_space("files").await.unwrap();
    let run = a.run();
    let work = async {
        s.put(
            "/a.txt",
            crate::PutSource::Bytes(b"hello".to_vec()),
            crate::PutOptions::default(),
        )
        .await
        .unwrap();
        for _ in 0..10_000 {
            if s.pending().await.unwrap().is_empty() {
                break;
            }
            crate::testing::yield_now().await;
        }
        assert!(
            s.pending().await.unwrap().is_empty(),
            "run() flushed the write"
        );
        a.shutdown();
    };
    match select(run, Box::pin(work)).await {
        Either::Left((r, _)) => r.unwrap(),
        Either::Right((_, run)) => run.await.unwrap(),
    }
    let n = s.node("/a.txt").await.unwrap().unwrap();
    assert_eq!(n.read_all().await.unwrap(), b"hello");
}

/// The same v1 page, key and storage envelope as the native compact fixture.
#[wasm_bindgen_test]
fn compact_pages_match_native() {
    use fsync_prolly::{CompactPages, Page, PageSealer, page};
    let pt = page::encode(&Page::Leaf(vec![(b"photo".to_vec(), vec![0x61; 4096])]))
        .unwrap()
        .0;
    let sealer = CompactPages(SpaceChunking::new(&DedupKey::from_bytes([7; 32])));
    let (r, ct) = sealer.seal_page(&pt).unwrap();
    assert_eq!(
        hex::encode(r.id.0),
        "1966eeccfdc991825ec51f7b60ccf12007720df10b1babf914da11be2a9bf459"
    );
    assert_eq!(r.open(&ct).unwrap(), pt);
}
