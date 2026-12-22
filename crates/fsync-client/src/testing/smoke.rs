//! The offline space scenario of the wasm smoke test W-4 (client.md C-21), shared with a
//! native twin so it runs on every target.

use fsync_proto::ids::HEAD_0;

use crate::api::testing::ScriptedTransport;
use crate::error::{Error, TamperCheck};
use crate::host::Method;
use crate::inner::SpaceStatus;
use crate::keyring::keys::Deriver;
use crate::log::Applied;
use crate::log::build::build_batch;
use crate::meta::MetaValue;
use crate::objects::Stage;
use crate::testing::fixtures::{AccountFixture, SpaceFixture};
use crate::{PutOptions, PutSource};

/// `len` pseudo-random bytes (BLAKE3 XOF of a fixed seed, C-21 W-2).
pub(crate) fn w2_data(len: usize) -> Vec<u8> {
    let mut data = vec![0u8; len];
    fsync_crypto::hash::kdf_xof(&[9; 32], "fsync chunk v1", &[b"w2"], &mut data);
    data
}

/// C-21 W-4: entry 0 → `AccountState`; genesis + epoch 0 verified by `KeyringState` with
/// C-6.7 against the local chain; one batch (tree create, version op for the W-2 object,
/// meta op) built and signed by `log::build`; head computed; `log::verify` accepts it; ops
/// applied; the listing shows the node with its name and meta; the FK is unwrapped from the
/// verified head and the object read back from `Pending` blobs. Negative: a flipped op byte
/// → `MerkleRoot`; a wrong head → `HeadChain`; `keyring_len` beyond the keyring →
/// `KeyringIncomplete`.
pub(crate) async fn offline_space(len: usize) {
    let acct = AccountFixture::new("w");
    let mut sp = SpaceFixture::new(&acct);
    let (inner, id) = sp.inner_with_view(&acct);
    let cell = inner.space_cell(&sp.space_id).unwrap();
    let data = w2_data(len);
    let prov = {
        let mut st = cell.state.lock().await;
        crate::tree::prov_locked(&inner, &cell, &mut st)
            .await
            .unwrap()
    };
    let mut stage = Stage::new(&inner, &cell, &prov).unwrap();
    let node = stage
        .put(
            &inner,
            &cell,
            "/w.bin",
            PutSource::Bytes(data.clone()),
            PutOptions {
                meta: vec![("k".into(), MetaValue::Int(1))],
                ..PutOptions::default()
            },
        )
        .await
        .unwrap();
    let kinds: Vec<&str> = stage.ops.iter().map(|o| o.kind.as_str()).collect();
    assert_eq!(kinds, vec!["tree", "version", "meta"]);
    let view = cell.view().unwrap();
    let keys = Deriver::new(&inner).epoch_keys(&sp.space_id, 0).unwrap();
    let built = build_batch(
        &sp.space_id,
        &view,
        &keys,
        &id,
        &cell.rec(),
        &stage.ops,
        1 << 20,
    )
    .unwrap();
    let head = fsync_proto::log::log_head(&HEAD_0, &built.bytes);

    // Negative: a flipped op byte → MerkleRoot.
    {
        let (inner2, _) = sp.inner_with_view(&acct);
        let c2 = inner2.space_cell(&sp.space_id).unwrap();
        let mut b = built.batch.clone();
        let mut ct = b.ops[0].ct.0.clone();
        ct[10] ^= 1;
        b.ops[0].ct = fsync_proto::codec::Bytes(ct);
        let bytes = fsync_proto::codec::Encode::to_cbor(&b);
        let h = fsync_proto::log::log_head(&HEAD_0, &bytes);
        let mut st = c2.state.lock().await;
        let r = crate::log::apply_records(&inner2, &c2, &mut st, vec![(1, h, bytes)]).await;
        assert!(matches!(r, Err(Error::Tamper(ref t)) if t.check == TamperCheck::MerkleRoot));
    }
    // Negative: a wrong head → HeadChain.
    {
        let (inner2, _) = sp.inner_with_view(&acct);
        let c2 = inner2.space_cell(&sp.space_id).unwrap();
        let mut st = c2.state.lock().await;
        let r = crate::log::apply_records(
            &inner2,
            &c2,
            &mut st,
            vec![(1, fsync_proto::ids::Head([7; 32]), built.bytes.clone())],
        )
        .await;
        assert!(matches!(r, Err(Error::Tamper(ref t)) if t.check == TamperCheck::HeadChain));
    }
    // Negative: keyring_len beyond the verified keyring → KeyringIncomplete (no tamper).
    {
        let t = ScriptedTransport::new();
        let pinned = sp.raw()[1].clone();
        t.expect(Method::Get, "/keyring?after=0", 200, pinned);
        t.expect(Method::Get, "/keyring?after=1", 200, Vec::new());
        let (inner2, id2) = sp.inner_with_view_t(&acct, t.clone());
        inner2.api.sessions.install_for_test("tok", [5; 32]);
        sp.rotate_epoch(&acct, false);
        let (ahead, _) = sp.inner_with_view(&acct);
        let ac = ahead.space_cell(&sp.space_id).unwrap();
        let av = ac.view().unwrap();
        let k1 = Deriver::new(&ahead).epoch_keys(&sp.space_id, 1).unwrap();
        let b = build_batch(&sp.space_id, &av, &k1, &id2, &ac.rec(), &stage.ops, 1 << 20).unwrap();
        let h = fsync_proto::log::log_head(&HEAD_0, &b.bytes);
        let c2 = inner2.space_cell(&sp.space_id).unwrap();
        let mut st = c2.state.lock().await;
        let r = crate::log::apply_records(&inner2, &c2, &mut st, vec![(1, h, b.bytes)]).await;
        assert!(
            matches!(
                r,
                Ok(Applied::Stopped(crate::log::verify::Stop::KeyringAhead))
            ),
            "{r:?} {:?}",
            t.requests()
                .iter()
                .map(|r| r.url.clone())
                .collect::<Vec<_>>()
        );
        drop(st);
        assert_eq!(*c2.status.borrow(), SpaceStatus::KeyringIncomplete);
        assert!(!c2.is_faulted());
    }

    // Positive: verified, applied, listed, read back.
    {
        let mut st = cell.state.lock().await;
        let r = crate::log::apply_records(&inner, &cell, &mut st, vec![(1, head, built.bytes)])
            .await
            .unwrap();
        assert_eq!(r, Applied::Done);
    }
    assert_eq!(cell.rec().seq, 1);
    let space = crate::Space {
        inner: inner.clone(),
        id: sp.space_id,
    };
    let ls = space.list("/").await.unwrap();
    assert_eq!(ls.len(), 1);
    assert_eq!(ls[0].name, "w.bin");
    assert_eq!(ls[0].node_id, node);
    let n = space.node("/w.bin").await.unwrap().unwrap();
    assert_eq!(n.meta().get("k").await.unwrap(), Some(MetaValue::Int(1)));
    // The FK was unwrapped from the verified op (C-9.3); the chunks are the Pending blobs.
    assert_eq!(n.read_all().await.unwrap(), data);
}
