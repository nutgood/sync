//! Log verification tests (client.md C-9; spec 6.5 steps 1–6, C-9.2 steps 0, 7, 8, C-9.3,
//! C-9.4, C-9.5).

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::secret::AeadKey;
use fsync_proto::codec::{Bytes, Encode, from_slice};
use fsync_proto::ids::{HEAD_0, Head, NodeTag, SpaceId};
use fsync_proto::log::{Batch, next_head};
use fsync_proto::op::{
    ENVELOPE_VERSION, EnvelopeFields, OpKind, OpPlain, PayloadBody, PayloadHeader, seal_op,
};
use fsync_tree::{MetaOp, ROOT};
use pollster::block_on;

use super::*;
use crate::api::testing::ScriptedTransport;
use crate::error::TamperCheck;
use crate::events::Event;
use crate::host::Method;
use crate::inner::{Identity, Inner, KeyringView, SpaceCell, SpaceStatus};
use crate::keyring::keys::{Deriver, EpochKeys};
use crate::log::build::{build_batch, plain_meta};
use crate::meta::MetaValue;
use crate::session::Creds;
use crate::store::{OwnBatch, PlainOp, SpaceRecord, anchor_check_key, own_batch_key, table};
use crate::testing::fixtures::{AccountFixture, SpaceFixture};

struct Env {
    acct: AccountFixture,
    sp: SpaceFixture,
    inner: Rc<Inner>,
    id: Rc<Identity>,
    t: ScriptedTransport,
    /// Server-side position.
    seq: u64,
    head: Head,
}

fn meta(i: i64) -> PlainOp {
    let mut set = BTreeMap::new();
    set.insert("k".to_string(), Some(MetaValue::Int(i).to_bytes()));
    plain_meta(&MetaOp { node: ROOT, set })
}

impl Env {
    fn new() -> Env {
        Self::with(|_, _| {})
    }

    fn with(f: impl FnOnce(&AccountFixture, &mut SpaceFixture)) -> Env {
        let acct = AccountFixture::new("dev");
        let mut sp = SpaceFixture::new(&acct);
        f(&acct, &mut sp);
        let t = ScriptedTransport::new();
        let (inner, id) = sp.inner_with_view_t(&acct, t.clone());
        inner.api.sessions.install_for_test("tok", [5; 32]);
        Env {
            acct,
            sp,
            inner,
            id,
            t,
            seq: 0,
            head: HEAD_0,
        }
    }

    fn cell(&self) -> Rc<SpaceCell> {
        self.inner.space_cell(&self.sp.space_id).unwrap()
    }

    fn view(&self) -> Rc<KeyringView> {
        self.cell().view().unwrap()
    }

    fn keys(&self, e: u32) -> Rc<EpochKeys> {
        Deriver::new(&self.inner)
            .epoch_keys(&self.sp.space_id, e)
            .unwrap()
    }

    /// A batch from this device signed with `device_seq` and seen = the given position.
    fn sign_with(&self, ops: &[PlainOp], device_seq: u64, seen: (u64, Head)) -> Vec<u8> {
        let view = self.view();
        let e = view.state.current_epoch().unwrap();
        let mut rec = self.cell().rec();
        rec.device_seq = device_seq - 1;
        rec.seq = seen.0;
        rec.head = seen.1;
        build_batch(
            &self.sp.space_id,
            &view,
            &self.keys(e),
            &self.id,
            &rec,
            ops,
            1 << 20,
        )
        .unwrap()
        .bytes
    }

    /// The next batch the server would accept from this device.
    fn next(&self, i: i64) -> Vec<u8> {
        let ds = self.seq + 1; // one batch per seq in these tests, all from this device
        self.sign_with(&[meta(i)], ds, (self.seq, self.head))
    }

    /// Appends to the server-side position; returns the record.
    fn serve(&mut self, b: Vec<u8>) -> (u64, Head, Vec<u8>) {
        let h = fsync_proto::log::log_head(&self.head, &b);
        self.seq += 1;
        self.head = h;
        (self.seq, h, b)
    }

    fn apply(&self, recs: Vec<(u64, Head, Vec<u8>)>) -> Result<Applied, Error> {
        let cell = self.cell();
        block_on(async {
            let mut st = cell.state.lock().await;
            apply_records(&self.inner, &cell, &mut st, recs).await
        })
    }

    fn tamper_check(&self, r: Result<Applied, Error>) -> TamperCheck {
        match r {
            Err(Error::Tamper(rep)) => {
                assert!(
                    self.cell().is_faulted(),
                    "a tamper finding faults the space"
                );
                rep.check
            }
            other => panic!("expected tamper, got {other:?}"),
        }
    }
}

/// A batch with arbitrary fields, sealed with `k_op` at `epoch`, signed by `id`.
#[allow(clippy::too_many_arguments)]
fn custom_batch(
    space: &SpaceId,
    id: &Identity,
    k_op: &AeadKey,
    stk: &fsync_crypto::secret::SpaceTagKey,
    epoch: u32,
    keyring_len: u32,
    device_seq: u64,
    seen: (u64, Head),
) -> Vec<u8> {
    let o = meta(1);
    let mut d = fsync_proto::codec::Decoder::new(&o.body);
    let body = PayloadBody::decode_kind(OpKind::Meta, &mut d).unwrap();
    let env = seal_op(
        k_op,
        space,
        EnvelopeFields {
            epoch,
            plain: OpPlain::Meta,
            suite: 1,
            version: ENVELOPE_VERSION,
            node_tag: NodeTag(stk.node_tag(&ROOT.0)),
        },
        &PayloadHeader::tree(OpKind::Meta),
        &body,
    )
    .unwrap();
    let ops = vec![env];
    let mut b = Batch {
        root: Batch::compute_root(&ops),
        ops,
        sig: Bytes::default(),
        suite: 1,
        seen_seq: seen.0,
        space_id: *space,
        device_id: id.device_id(),
        seen_head: seen.1,
        account_id: id.account_id(),
        device_seq,
        keyring_len,
    };
    b.sign(&id.creds.keys.sig).unwrap();
    b.to_cbor()
}

/// spec 6.5 / C-9.2 / C-9.3 / C-5.3 item 2: a valid batch is verified, its ops applied
/// to the tree, and `(seq, head)`, `log_head`, `dev_seq`, `batch_log` and the overlay are
/// committed together.
#[test]
fn verifies_and_applies() {
    let mut env = Env::new();
    let mut events = env.inner.events.subscribe();
    let r = env.serve(env.next(7));
    let expect_head = r.1;
    assert_eq!(env.apply(vec![r]).unwrap(), Applied::Done);
    let rec = env.cell().rec();
    assert_eq!(rec.seq, 1);
    assert_eq!(rec.head, expect_head);
    assert_eq!(rec.tree_last, Some(crate::store::OpPosRecord(1, 0)));
    let s = env.sp.space_id;
    block_on(async {
        let db = &env.inner.db;
        assert_eq!(
            db.get(table::LOG_HEAD, &crate::store::seq_key(&s, 1))
                .await
                .unwrap(),
            Some(expect_head.0.to_vec())
        );
        let dev = db
            .get(
                table::DEV_SEQ,
                &crate::store::dev_seq_key(&s, &env.id.device_id()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dev, 1u64.to_be_bytes().to_vec());
        assert!(
            db.get(table::BATCH_LOG, &crate::store::seq_key(&s, 1))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            !db.scan_prefix(table::TREE_OVERLAY, &s.0)
                .await
                .unwrap()
                .is_empty()
        );
        // The op took effect in the verified tree.
        let cell = env.cell();
        let st = cell.state.lock().await;
        let root = st
            .tree
            .as_ref()
            .unwrap()
            .state
            .record(ROOT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            MetaValue::decode_bytes(root.meta.get("k").unwrap()),
            Some(MetaValue::Int(7))
        );
    });
    let mut saw_update = false;
    while let Some(e) = events.try_next() {
        if e == (Event::SpaceUpdated { space: s, seq: 1 }) {
            saw_update = true;
        }
    }
    assert!(saw_update);
}

/// spec 6.5 step 1: the head must chain from the verified head (`HeadChain`).
#[test]
fn head_chain() {
    let mut env = Env::new();
    let (seq, _, b) = env.serve(env.next(1));
    let c = env.apply(vec![(seq, Head([9; 32]), b)]);
    assert_eq!(env.tamper_check(c), TamperCheck::HeadChain);
    // C-9.4: the fault is persisted.
    let rec: SpaceRecord = block_on(env.inner.db.get_rec(table::SPACE, &env.sp.space_id.0))
        .unwrap()
        .unwrap();
    assert_eq!(rec.fault_report().unwrap().check, TamperCheck::HeadChain);
    // A faulted space verifies nothing more.
    let r = env.serve(env.next(2));
    assert!(matches!(env.apply(vec![r]), Err(Error::SpaceFaulted(_))));
}

/// spec 6.5 step 2: a flipped op byte breaks the Merkle root (`MerkleRoot`).
#[test]
fn merkle_root() {
    let mut env = Env::new();
    let mut b: Batch = from_slice(&env.next(1)).unwrap();
    b.ops[0].ct.0[3] ^= 1;
    let bytes = b.to_cbor();
    let r = env.serve(bytes);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::MerkleRoot
    );
}

/// spec 6.5 step 2: a modified signed field breaks the signature (`BatchSignature`).
#[test]
fn batch_signature() {
    let mut env = Env::new();
    let mut b: Batch = from_slice(&env.next(1)).unwrap();
    b.sig.0[10] ^= 1;
    let r = env.serve(b.to_cbor());
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::BatchSignature
    );
}

/// C-9.2 step 1: a batch of another space is `WrongSpace` (replay across spaces).
#[test]
fn wrong_space_replay() {
    let mut env = Env::new();
    let other = SpaceFixture::new(&env.acct);
    let (inner2, id2) = other.inner_with_view(&env.acct);
    let view2 = inner2.space_cell(&other.space_id).unwrap().view().unwrap();
    let k2 = Deriver::new(&inner2)
        .epoch_keys(&other.space_id, 0)
        .unwrap();
    let rec = SpaceRecord::new("org.example.app".into(), env.acct.account_id, None);
    let b = build_batch(
        &other.space_id,
        &view2,
        &k2,
        &id2,
        &rec,
        &[meta(1)],
        1 << 20,
    )
    .unwrap()
    .bytes;
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::WrongSpace
    );
}

/// C-9.2 step 1: truncated or non-canonical bytes are `NonCanonical`.
#[test]
fn non_canonical() {
    let mut env = Env::new();
    let b = env.next(1);
    let t = b[..b.len() - 2].to_vec();
    let r = env.serve(t);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::NonCanonical
    );
    let mut env = Env::new();
    let mut b = env.next(1);
    b.push(0);
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::NonCanonical
    );
}

/// spec 6.5 step 3: the author must be a writer at `keyring_len` (`RoleAtKeyring`).
#[test]
fn role_at_keyring() {
    let mut env = Env::new();
    let stranger = AccountFixture::new("stranger");
    env.inner
        .chains
        .borrow_mut()
        .insert(stranger.account_id, std::sync::Arc::new(stranger.chain()));
    let sid = Identity {
        creds: Rc::new(Creds {
            account_id: stranger.account_id,
            device_id: stranger.device_id,
            keys: stranger.device_copy(),
        }),
        akeys: Default::default(),
    };
    let view = env.view();
    let keys = env.keys(0);
    let rec = SpaceRecord::new("org.example.app".into(), env.acct.account_id, None);
    let b = build_batch(
        &env.sp.space_id,
        &view,
        &keys,
        &sid,
        &rec,
        &[meta(1)],
        1 << 20,
    )
    .unwrap()
    .bytes;
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::RoleAtKeyring
    );
}

/// spec 6.5 step 3a: every op is in the newest epoch at `keyring_len` (`EpochAtKeyring`).
#[test]
fn epoch_at_keyring() {
    let mut env = Env::with(|a, sp| sp.rotate_epoch(a, false));
    let k0 = env.keys(0);
    let b = custom_batch(
        &env.sp.space_id,
        &env.id,
        &k0.sek.op_key(),
        &k0.stk,
        0,
        3,
        1,
        (0, HEAD_0),
    );
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::EpochAtKeyring
    );
}

/// spec 6.5 step 4 / C-22 SI-5: a batch that leaves out an entry committed before it
/// (`keyring_len` below the anchored prefix) is `KeyringAnchor`.
#[test]
fn keyring_anchor() {
    let mut env = Env::with(|a, sp| sp.rotate_epoch(a, false));
    let k0 = env.keys(0);
    let b = custom_batch(
        &env.sp.space_id,
        &env.id,
        &k0.sek.op_key(),
        &k0.stk,
        0,
        2,
        1,
        (0, HEAD_0),
    );
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::KeyringAnchor
    );
}

/// spec 6.5 step 5: `device_seq` continues per device (first is 1; no gaps; no replays).
#[test]
fn device_seq() {
    // First batch must be 1 when verified from genesis.
    let mut env = Env::new();
    let b = env.sign_with(&[meta(1)], 2, (0, HEAD_0));
    let r = env.serve(b);
    assert_eq!(env.tamper_check(env.apply(vec![r])), TamperCheck::DeviceSeq);
    // A gap after a verified batch.
    let mut env = Env::new();
    let r1 = env.serve(env.next(1));
    env.apply(vec![r1]).unwrap();
    let b = env.sign_with(&[meta(2)], 3, (env.seq, env.head));
    let r = env.serve(b);
    assert_eq!(env.tamper_check(env.apply(vec![r])), TamperCheck::DeviceSeq);
}

/// spec 6.5 step 6: `seen_seq < seq` and `seen_head` equals the verified head there.
#[test]
fn seen_head() {
    let mut env = Env::new();
    let r1 = env.serve(env.next(1));
    env.apply(vec![r1]).unwrap();
    let b = env.sign_with(&[meta(2)], 2, (1, Head([7; 32])));
    let r = env.serve(b);
    assert_eq!(env.tamper_check(env.apply(vec![r])), TamperCheck::SeenHead);
    // seen_seq beyond the batch's own position.
    let mut env = Env::new();
    let r1 = env.serve(env.next(1));
    let h1 = r1.1;
    env.apply(vec![r1]).unwrap();
    let b = env.sign_with(&[meta(2)], 2, (2, h1));
    let r = env.serve(b);
    assert_eq!(env.tamper_check(env.apply(vec![r])), TamperCheck::SeenHead);
}

/// C-9.4 / C-9.2 step 0: a record at a verified position must be identical (skip);
/// otherwise the view does not extend the pinned `(seq, head)` (`NotExtending`).
#[test]
fn not_extending_and_replay() {
    let mut env = Env::new();
    let r1 = env.serve(env.next(1));
    env.apply(vec![r1.clone()]).unwrap();
    // Replayed identical record: skipped.
    assert_eq!(env.apply(vec![r1.clone()]).unwrap(), Applied::Done);
    assert_eq!(env.cell().rec().seq, 1);
    // Same seq, other content.
    let other = env.sign_with(&[meta(9)], 1, (0, HEAD_0));
    let h = next_head(&HEAD_0, &fsync_proto::ids::batch_id(&other));
    let c = env.apply(vec![(1, h, other)]);
    assert_eq!(env.tamper_check(c), TamperCheck::NotExtending);
}

/// C-9.2 step 0: a record beyond `seq + 1` is a gap: nothing applied, refetch.
#[test]
fn gap_is_not_applied() {
    let mut env = Env::new();
    let _r1 = env.serve(env.next(1));
    let r2 = env.serve(env.sign_with(&[meta(2)], 2, (1, env.head)));
    assert_eq!(env.apply(vec![r2]).unwrap(), Applied::Gap);
    assert_eq!(env.cell().rec().seq, 0);
    assert!(!env.cell().is_faulted());
}

/// C-9.2 step 7 / C-22 SI-24: a keyring entry anchored at this seq naming another head is
/// `KeyringFork`; a matching one is deleted.
#[test]
fn anchor_check_rows() {
    let mut env = Env::new();
    let s = env.sp.space_id;
    let mut b = WriteBatch::default();
    b.put(table::ANCHOR_CHECK, anchor_check_key(&s, 1, 5), vec![1; 32]);
    block_on(env.inner.db.commit(b)).unwrap();
    let r = env.serve(env.next(1));
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::KeyringFork
    );

    let mut env = Env::new();
    let s = env.sp.space_id;
    let r = env.serve(env.next(1));
    let mut b = WriteBatch::default();
    b.put(
        table::ANCHOR_CHECK,
        anchor_check_key(&s, 1, 5),
        r.1.0.to_vec(),
    );
    block_on(env.inner.db.commit(b)).unwrap();
    env.apply(vec![r]).unwrap();
    assert!(
        block_on(env.inner.db.scan_prefix(table::ANCHOR_CHECK, &s.0))
            .unwrap()
            .is_empty()
    );
}

/// C-9.2 step 8: a batch from this device matching its `own_batch` row commits the
/// intent; a different batch under the same `device_seq` is `DeviceSeqCollision`.
#[test]
fn own_batches() {
    let mut env = Env::new();
    let s = env.sp.space_id;
    let cell = env.cell();
    cell.initial_log_covered.set(true);
    let intent = block_on(crate::outbox::enqueue(
        &env.inner,
        &s,
        "t".into(),
        vec![meta(3)],
        vec![],
        0,
        |_| WriteBatch::default(),
    ))
    .unwrap();
    block_on(crate::outbox::sign_intent(&env.inner, &cell, intent)).unwrap();
    let i: crate::store::Intent = block_on(
        env.inner
            .db
            .get_rec(table::OUTBOX, &crate::store::outbox_key(&s, intent)),
    )
    .unwrap()
    .unwrap();
    assert_eq!(i.state, crate::store::IntentState::Sent);
    assert_eq!(cell.rec().device_seq, 1);
    let mut events = env.inner.events.subscribe();
    let r = env.serve(i.signed.unwrap().bytes.0);
    env.apply(vec![r]).unwrap();
    assert!(
        block_on(crate::outbox::intents(&env.inner, &s))
            .unwrap()
            .is_empty()
    );
    let mut committed = false;
    while let Some(e) = events.try_next() {
        if matches!(e, Event::WriteCommitted { intent: x, seq: 1, .. } if x == intent) {
            committed = true;
        }
    }
    assert!(committed);

    // Collision.
    let mut env = Env::new();
    let s = env.sp.space_id;
    let mut b = WriteBatch::default();
    crate::store::put_rec(
        &mut b,
        table::OWN_BATCH,
        own_batch_key(&s, 1),
        &OwnBatch {
            batch_id: fsync_proto::ids::BatchId([3; 32]),
            intent_id: 1,
        },
    );
    block_on(env.inner.db.commit(b)).unwrap();
    let r = env.serve(env.next(1));
    // A pull overtaking the reply waits without accepting the record.
    // Dropping the request must not leave collision detection disabled.
    {
        let cell = env.cell();
        let _request = crate::outbox::AppendGuard::start(&cell, 1, 1);
        assert_eq!(
            env.apply(vec![r.clone()]).unwrap(),
            Applied::Stopped(verify::Stop::AwaitingAppend)
        );
        assert_eq!(cell.rec().seq, 0);
    }
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::DeviceSeqCollision
    );
}

/// A disappearing HTTP request leaves the durable signed intent unresolved.
/// The next pull must wait for the retry without adopting a conflicting
/// record on the mere assumption that a backup was restored.
#[test]
fn interrupted_append_recovery_waits_for_a_definite_answer() {
    for received in [false, true] {
        let mut env = Env::new();
        let s = env.sp.space_id;
        let cell = env.cell();
        cell.initial_log_covered.set(true);
        let id = block_on(crate::outbox::enqueue(
            &env.inner,
            &s,
            "recover".into(),
            vec![meta(2)],
            vec![],
            0,
            |_| WriteBatch::default(),
        ))
        .unwrap();
        block_on(crate::outbox::sign_intent(&env.inner, &cell, id)).unwrap();
        let r = env.serve(env.next(1));
        let mut problem = crate::Problem::new(crate::ProtoErrorCode::BadDeviceSeq, "retry");
        problem.seq = Some(1);
        let refused = Err(Error::server(problem));
        {
            let request = crate::outbox::AppendGuard::start(&cell, id, 1);
            if received {
                // The recovery pull never completed.
                request.received(&refused);
            }
        }
        assert_eq!(
            env.apply(vec![r.clone()]).unwrap(),
            Applied::Stopped(verify::Stop::AwaitingAppend)
        );
        assert_eq!(cell.rec().seq, 0);
        let request = crate::outbox::AppendGuard::start(&cell, id, 1);
        request.received(&refused);
        assert_eq!(env.apply(vec![r]).unwrap(), Applied::Done);
        assert_eq!(cell.rec().seq, 1);
        let queue = block_on(crate::outbox::intents(&env.inner, &s)).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, id);
        assert!(queue[0].signed.is_none());
        assert!(!cell.initial_log_covered.get());
    }
}

#[test]
fn a_restored_refusal_preserves_the_block_until_the_user_decides() {
    use crate::store::IntentState;
    for committed in [false, true] {
        let mut env = Env::new();
        let cell = env.cell();
        cell.initial_log_covered.set(true);
        let s = cell.id;
        let id = block_on(crate::outbox::enqueue(
            &env.inner,
            &s,
            "recover".into(),
            vec![meta(2)],
            vec![],
            0,
            |_| WriteBatch::default(),
        ))
        .unwrap();
        block_on(crate::outbox::sign_intent(&env.inner, &cell, id)).unwrap();
        let intent = block_on(crate::outbox::intents(&env.inner, &s))
            .unwrap()
            .remove(0);
        let original = intent.signed.as_ref().unwrap().bytes.0.clone();
        // The original reply was lost. The reader's next append was refused
        // before the sequence check. Only the verified log tells us what won.
        block_on(crate::outbox::block(
            &env.inner,
            &s,
            intent,
            crate::ProtoErrorCode::NotWriter,
        ))
        .unwrap();
        let r = env.serve(if committed { original } else { env.next(1) });
        assert_eq!(env.apply(vec![r]).unwrap(), Applied::Done);
        assert_eq!(cell.rec().seq, 1);
        let queue = block_on(crate::outbox::intents(&env.inner, &s)).unwrap();
        if committed {
            assert!(queue.is_empty());
        } else {
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].id, id);
            assert_eq!(queue[0].state, IntentState::Blocked);
            assert_eq!(queue[0].blocked.as_deref(), Some("not_writer"));
            assert!(queue[0].signed.is_none());
            block_on(crate::outbox::cancel(&env.inner, &cell, id)).unwrap();
            // Cancelling the displaced signature cannot rewind a verified sequence.
            assert_eq!(cell.rec().device_seq, 1);
        }
    }
}

#[test]
fn an_accepted_append_cannot_displace_a_different_pending_signature() {
    let mut env = Env::new();
    let cell = env.cell();
    cell.initial_log_covered.set(true);
    let id = block_on(crate::outbox::enqueue(
        &env.inner,
        &cell.id,
        "new".into(),
        vec![meta(2)],
        vec![],
        0,
        |_| WriteBatch::default(),
    ))
    .unwrap();
    block_on(crate::outbox::sign_intent(&env.inner, &cell, id)).unwrap();
    let request = crate::outbox::AppendGuard::start(&cell, id, 1);
    request.received(&Ok(false));
    let other = env.serve(env.next(1));
    assert_eq!(
        env.tamper_check(env.apply(vec![other])),
        TamperCheck::DeviceSeqCollision
    );
}

#[test]
fn a_reopened_root_waits_for_log_coverage_before_signing() {
    let env = Env::new();
    let cell = env.cell();
    let id = block_on(crate::outbox::enqueue(
        &env.inner,
        &cell.id,
        "offline".into(),
        vec![meta(2)],
        vec![],
        0,
        |_| WriteBatch::default(),
    ))
    .unwrap();
    env.t.expect_error(
        Method::Get,
        "/v1/spaces/",
        crate::host::TransportError::Timeout,
    );
    assert!(matches!(
        block_on(crate::outbox::sign_intent(&env.inner, &cell, id)),
        Err(Error::Offline)
    ));
    assert_eq!(cell.rec().device_seq, 0);
    let queue = block_on(crate::outbox::intents(&env.inner, &cell.id)).unwrap();
    assert!(queue[0].signed.is_none());
}

/// C-9.3 step 1 / spec 7.1: an op that does not open under the held key has no effect,
/// emits `FaultyOp`, and the batch is still verified.
#[test]
fn faulty_op_no_effect() {
    let mut env = Env::new();
    let k = env.keys(0);
    let wrong = AeadKey::from_bytes([1; 32]);
    let b = custom_batch(
        &env.sp.space_id,
        &env.id,
        &wrong,
        &k.stk,
        0,
        2,
        1,
        (0, HEAD_0),
    );
    let mut events = env.inner.events.subscribe();
    let r = env.serve(b);
    assert_eq!(env.apply(vec![r]).unwrap(), Applied::Done);
    assert_eq!(env.cell().rec().seq, 1);
    let mut faulty = false;
    while let Some(e) = events.try_next() {
        if matches!(
            e,
            Event::FaultyOp {
                seq: 1,
                index: 0,
                ..
            }
        ) {
            faulty = true;
        }
    }
    assert!(faulty);
}

/// C-9.3 step 0: without the epoch key, ops are never applied (status `KeyUnavailable`,
/// no tamper report).
#[test]
fn key_unavailable_stops() {
    let mut env = Env::new();
    let r = env.serve(env.next(1));
    env.inner.sek_cache.borrow_mut().clear();
    env.id.akeys.borrow_mut().clear();
    assert!(matches!(
        env.apply(vec![r]).unwrap(),
        Applied::Stopped(verify::Stop::KeyUnavailable)
    ));
    assert_eq!(*env.cell().status.borrow(), SpaceStatus::KeyUnavailable);
    assert!(!env.cell().is_faulted());
}

/// C-9.2 step 2: `keyring_len` beyond the verified keyring → fetch the keyring and retry;
/// still ahead → `KeyringIncomplete` status without a tamper report.
#[test]
fn keyring_ahead() {
    let mut env = Env::new();
    let k = env.keys(0);
    let b = custom_batch(
        &env.sp.space_id,
        &env.id,
        &k.sek.op_key(),
        &k.stk,
        0,
        5,
        1,
        (0, HEAD_0),
    );
    // The refetch returns the pinned entry only (nothing new).
    let pinned = env.sp.raw()[1].clone();
    env.t.expect(Method::Get, "/keyring?after=0", 200, pinned);
    env.t
        .expect(Method::Get, "/keyring?after=1", 200, Vec::new());
    let r = env.serve(b);
    assert!(matches!(
        env.apply(vec![r]).unwrap(),
        Applied::Stopped(verify::Stop::KeyringAhead)
    ));
    assert_eq!(*env.cell().status.borrow(), SpaceStatus::KeyringIncomplete);
    assert!(!env.cell().is_faulted());
    assert_eq!(env.t.pending(), 0);
}

/// spec 6.5 step 2 / C-6.7: a signer device unknown to the served chain is
/// `DeviceNotValid`.
#[test]
fn device_not_valid() {
    let mut env = Env::new();
    // Claim our account with a device the chain does not have.
    let other = AccountFixture::new("x");
    let fake = Identity {
        creds: Rc::new(Creds {
            account_id: env.acct.account_id,
            device_id: other.device_id,
            keys: other.device_copy(),
        }),
        akeys: Default::default(),
    };
    let view = env.view();
    let keys = env.keys(0);
    let rec = SpaceRecord::new("org.example.app".into(), env.acct.account_id, None);
    let b = build_batch(
        &env.sp.space_id,
        &view,
        &keys,
        &fake,
        &rec,
        &[meta(1)],
        1 << 20,
    )
    .unwrap()
    .bytes;
    // The client fetches the chain looking for the device: the server serves the real one.
    let mut chain = Vec::new();
    for e in &env.acct.entries {
        chain.extend_from_slice(e);
    }
    env.inner.chains.borrow_mut().clear();
    env.t.expect(Method::Get, "/chain", 200, chain);
    env.t.expect(Method::Get, "/chain", 200, Vec::new());
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::DeviceNotValid
    );
}

/// spec 6.5 step 2 / spec 4.2 "Authority" (encoding.md note proto-3): a device in the
/// member's chain that does not hold the account key the membership names (e.g. one a
/// server self-enrolled) cannot sign batches; the chain is refetched once, then
/// `DeviceNotValid`. Once granted the key, the same device's batch verifies.
#[test]
fn keyless_device_cannot_sign_batch() {
    let mut env = Env::new();
    let i = env.acct.enroll_keyless_device("rogue");
    let rogue = &env.acct.others[i];
    let rogue_id = fsync_proto::ids::DeviceId(rogue.device_id());
    let sid = Identity {
        creds: Rc::new(Creds {
            account_id: env.acct.account_id,
            device_id: rogue_id,
            keys: fsync_crypto::device::DeviceKeys::from_seeds(rogue.kem.seed(), rogue.sig.seed()),
        }),
        akeys: Default::default(),
    };
    env.inner
        .chains
        .borrow_mut()
        .insert(env.acct.account_id, std::sync::Arc::new(env.acct.chain()));
    let view = env.view();
    let keys = env.keys(0);
    let rec = SpaceRecord::new("org.example.app".into(), env.acct.account_id, None);
    let b = build_batch(
        &env.sp.space_id,
        &view,
        &keys,
        &sid,
        &rec,
        &[meta(1)],
        1 << 20,
    )
    .unwrap()
    .bytes;
    // The refetch serves nothing new after the pinned entry: still no grant.
    env.t.expect(
        Method::Get,
        "/chain",
        200,
        env.acct.entries.last().unwrap().clone(),
    );
    env.t.expect(Method::Get, "/chain", 200, Vec::new());
    let r = env.serve(b);
    assert_eq!(
        env.tamper_check(env.apply(vec![r])),
        TamperCheck::DeviceNotValid
    );
    assert_eq!(env.t.pending(), 0);
}

/// C-9.4 / C-5.3: the committed state survives a reopen over the same store.
#[test]
fn persisted_state_reloads() {
    let mut env = Env::new();
    let r = env.serve(env.next(4));
    env.apply(vec![r]).unwrap();
    let r = env.serve(env.next(5));
    env.apply(vec![r]).unwrap();
    let cell = env.cell();
    // Drop the in-memory tree and reload it from table 19 + tree_last.
    block_on(async {
        let mut st = cell.state.lock().await;
        st.tree = None;
        assert!(ensure_tree(&env.inner, &cell, &mut st).await.unwrap());
        let root = st
            .tree
            .as_ref()
            .unwrap()
            .state
            .record(ROOT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            MetaValue::decode_bytes(root.meta.get("k").unwrap()),
            Some(MetaValue::Int(5))
        );
    });
    // And verification continues from the persisted position.
    let r = env.serve(env.next(6));
    env.apply(vec![r]).unwrap();
    assert_eq!(env.cell().rec().seq, 3);
}

/// C-9.5: a signed batch has `device_seq = space.device_seq + 1`, `seen = (seq, head)`,
/// every op in the newest epoch, the Merkle root of its ops, and a signature over
/// `signed_body` under `Batch::SIG_CTX`; oversize batches are `TxTooLarge`.
#[test]
fn batch_building() {
    let env = Env::new();
    let view = env.view();
    let keys = env.keys(0);
    let mut rec = env.cell().rec();
    rec.device_seq = 4;
    rec.seq = 9;
    rec.head = Head([2; 32]);
    let built = build_batch(
        &env.sp.space_id,
        &view,
        &keys,
        &env.id,
        &rec,
        &[meta(1), meta(2)],
        1 << 20,
    )
    .unwrap();
    let b = &built.batch;
    assert_eq!(b.device_seq, 5);
    assert_eq!((b.seen_seq, b.seen_head), (9, Head([2; 32])));
    assert_eq!(b.keyring_len, 2);
    assert!(b.ops.iter().all(|o| o.epoch == 0));
    assert_eq!(b.root, Batch::compute_root(&b.ops));
    let sig = fsync_crypto::sig::Signature::from_bytes(&b.sig).unwrap();
    env.id
        .creds
        .keys
        .sig
        .public_key()
        .verify(Batch::SIG_CTX, &[&b.signed_body()], &sig)
        .unwrap();
    assert!(b.ops.iter().all(|o| o.ct.len() % 256 == 0));
    assert!(matches!(
        build_batch(
            &env.sp.space_id,
            &view,
            &keys,
            &env.id,
            &rec,
            &[meta(1)],
            100
        ),
        Err(Error::TxTooLarge)
    ));
    // Not the newest epoch's keys.
    let env2 = Env::with(|a, sp| sp.rotate_epoch(a, false));
    let k0 = env2.keys(0);
    let rec2 = env2.cell().rec();
    assert!(
        build_batch(
            &env2.sp.space_id,
            &env2.view(),
            &k0,
            &env2.id,
            &rec2,
            &[meta(1)],
            1 << 20
        )
        .is_err()
    );
}

/// C-9.2: groups of records are verified in order and committed; a tamper in the middle
/// commits the verified prefix and faults the space.
#[test]
fn group_with_bad_tail() {
    let mut env = Env::new();
    let r1 = env.serve(env.next(1));
    let b2 = env.next(2);
    let (s2, _, b2) = env.serve(b2);
    let c = env.apply(vec![r1, (s2, Head([0xee; 32]), b2)]);
    assert_eq!(env.tamper_check(c), TamperCheck::HeadChain);
    assert_eq!(env.cell().rec().seq, 1);
}

/// C-9.2 / C-9.3 step 0 / C-5.3 item 2: a record whose epoch key is not obtainable stops
/// the group *before* the running position moves; the committed `(seq, head)` and
/// `dev_seq` cover only the applied prefix, and the stopped record is applied once the key
/// becomes obtainable (it is not skipped as "already verified").
#[test]
fn key_unavailable_mid_group_commits_prefix_only() {
    let mut env = Env::new();
    let k0 = env.keys(0);
    let b1 = custom_batch(
        &env.sp.space_id,
        &env.id,
        &k0.sek.op_key(),
        &k0.stk,
        0,
        2,
        1,
        (0, HEAD_0),
    );
    let r1 = env.serve(b1);
    let h1 = r1.1;
    // Epoch 1 anchored after seq 1.
    env.sp.rotate_epoch_at(&env.acct, 1, h1);
    let view = env.sp.view(std::slice::from_ref(&env.sp.owner_chain));
    *env.cell().view.borrow_mut() = Some(Rc::new(view));
    let k1 = env.keys(1);
    let b2 = custom_batch(
        &env.sp.space_id,
        &env.id,
        &k1.sek.op_key(),
        &k1.stk,
        1,
        3,
        2,
        (1, h1),
    );
    let r2 = env.serve(b2);
    // Epoch 1 becomes unobtainable; epoch 0 stays cached.
    env.id.akeys.borrow_mut().clear();
    env.inner
        .sek_cache
        .borrow_mut()
        .remove(&(env.sp.space_id, 1));
    assert!(matches!(
        env.apply(vec![r1, r2.clone()]).unwrap(),
        Applied::Stopped(verify::Stop::KeyUnavailable)
    ));
    let rec = env.cell().rec();
    assert_eq!(rec.seq, 1, "the stopped record is not committed");
    assert_eq!(rec.head, h1);
    assert!(!env.cell().is_faulted());
    let ds = block_on(env.inner.db.get(
        table::DEV_SEQ,
        &crate::store::dev_seq_key(&env.sp.space_id, &env.id.device_id()),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(ds, 1u64.to_be_bytes().to_vec());
    // The key becomes obtainable again: the record is verified and applied now.
    env.inner
        .sek_cache
        .borrow_mut()
        .insert((env.sp.space_id, 1), k1);
    assert_eq!(env.apply(vec![r2]).unwrap(), Applied::Done);
    assert_eq!(env.cell().rec().seq, 2);
}

// ---------------------------------------------------------------- C-9.7 bootstrapping

/// The verified root's metadata field `k` as an integer.
fn root_k(cell: &SpaceCell) -> Option<i64> {
    block_on(async {
        let st = cell.state.lock().await;
        let t = st.tree.as_ref()?;
        let r = t.state.record(ROOT).await.unwrap()?;
        match MetaValue::decode_bytes(r.meta.get("k")?) {
            Some(MetaValue::Int(i)) => Some(i),
            _ => None,
        }
    })
}

/// A writer's log of two records, a checkpoint at seq 2 sealed from its verified tree, and
/// the checkpoint entry; returns `(records, checkpoint info, object, root page)`.
#[allow(clippy::type_complexity)]
fn checkpointed(
    env: &mut Env,
) -> (
    Vec<(u64, Head, Vec<u8>)>,
    fsync_proto::api::CheckpointInfo,
    Vec<u8>,
    Vec<(fsync_proto::ids::ChunkId, Vec<u8>)>,
) {
    let r1 = env.serve(env.next(1));
    let r2 = env.serve(env.next(2));
    assert_eq!(
        env.apply(vec![r1.clone(), r2.clone()]).unwrap(),
        Applied::Done
    );
    let e = env.view().state.current_epoch().unwrap();
    let k0 = env.keys(e);
    let cell = env.cell();
    let (pages, cp) = block_on(async {
        let st = cell.state.lock().await;
        let t = st.tree.as_ref().unwrap();
        let mut cc = fsync_tree::ChunkingCache::new();
        let pages = t.state.seal_checkpoint(&mut cc, &k0.dk).await.unwrap();
        let cp = fsync_tree::checkpoint::CheckpointRoot::from_root(2, &pages.root).unwrap();
        (pages, cp)
    });
    let (m, object) =
        fsync_tree::checkpoint::seal(&k0.sek.checkpoint_key(), env.sp.space_id, e, &cp).unwrap();
    let state_hash = fsync_proto::ids::Hash32(pages.root.hash.0);
    let entry = crate::keyring::build::sign_entry(
        env.sp.position(2, r2.1),
        fsync_proto::keyring::KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: 2,
            head: r2.1,
            edges_hash: fsync_proto::ids::EdgesHash(fsync_tree::checkpoint::edges(&cp).1),
            state_hash,
            manifest_id: m,
        }),
        &env.acct.keyring_signer(),
    )
    .unwrap();
    let n = env.sp.entries.len() as u32;
    env.sp.entries.push(entry);
    let view = env.sp.view(std::slice::from_ref(&env.sp.owner_chain));
    *env.cell().view.borrow_mut() = Some(Rc::new(view));
    let info = fsync_proto::api::CheckpointInfo {
        keyring_n: n,
        seq: 2,
        head: r2.1,
        manifest_id: m,
        state_hash,
        signed_at: fsync_proto::json::Time(0),
        objections: Vec::new(),
    };
    let page_list = pages
        .pages
        .iter()
        .map(|p| (p.r#ref.id, p.ciphertext.clone()))
        .collect();
    (vec![r1, r2], info, object, page_list)
}

fn chunk_reads(items: &[(fsync_proto::ids::ChunkId, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (id, ct) in items {
        out.extend(
            fsync_proto::api::ChunkRead {
                chunk_id: *id,
                ciphertext: Bytes(ct.clone()),
            }
            .to_cbor(),
        );
    }
    out
}

/// C-9.7 case 1 / C-12.3 / spec 6.7: a replica whose log is truncated below its position
/// starts from the newest checkpoint that matches its verified keyring entry: it opens
/// the `CheckpointRoot`, reads the tree through it, sets `seq`/`head`/`base_seq`/
/// `tree_base`, verifies the log after the checkpoint, and reloads the base later.
#[test]
fn bootstrap_from_checkpoint_when_truncated() {
    let mut a = Env::new();
    let (_, info, object, pages) = checkpointed(&mut a);
    let r3 = a.serve(a.next(3));
    // A fresh replica of the same account whose keyring includes the checkpoint entry.
    let t = ScriptedTransport::new();
    let (inner, _) = a.sp.inner_with_view_t(&a.acct, t.clone());
    inner.api.sessions.install_for_test("tok", [5; 32]);
    let cell = inner.space_cell(&a.sp.space_id).unwrap();
    let view = cell.view().unwrap();
    let summary = fsync_proto::api::SpaceSummary {
        inventory_at: None,
        space_id: a.sp.space_id,
        namespace: "org.example.app".into(),
        owner: a.acct.account_id,
        parent: None,
        role: fsync_proto::keyring::Role::Owner,
        checkpointer: true,
        seq: 3,
        head: r3.1,
        keyring_n: view.state.len() - 1,
        keyring_hash: view.state.head_hash(),
        oldest_seq: 3,
        region: "default".into(),
    };
    let s = a.sp.space_id.to_hex();
    t.expect(
        Method::Get,
        &format!("/v1/spaces/{s}"),
        200,
        serde_json::to_vec(&summary).unwrap(),
    );
    t.expect(
        Method::Get,
        "/checkpoints",
        200,
        serde_json::to_vec(&fsync_proto::api::Checkpoints {
            checkpoints: vec![info.clone()],
            oldest_seq: 3,
        })
        .unwrap(),
    );
    let obj_id = fsync_proto::ids::ChunkId(info.manifest_id.0);
    t.expect(
        Method::Post,
        "/chunks/read",
        200,
        chunk_reads(&[(obj_id, object)]),
    );
    t.expect(Method::Post, "/chunks/read", 200, chunk_reads(&pages));
    let mut log = Vec::new();
    log.extend(fsync_proto::log::log_record_bytes(r3.0, &r3.1, &r3.2));
    t.expect(Method::Get, "/log?after=2", 200, log);
    block_on(crate::sync_loop::catch_up(&inner, &cell)).unwrap();
    assert_eq!(t.pending(), 0);
    let rec = cell.rec();
    assert_eq!((rec.seq, rec.head, rec.base_seq), (3, r3.1, 2));
    assert_eq!(
        rec.tree_base.map(|b| (b.seq, b.cp_id)),
        Some((2, info.manifest_id))
    );
    assert_eq!(root_k(&cell), Some(3));
    assert_eq!(*cell.status.borrow(), SpaceStatus::Ok);
    // C-11.2: the tree reloads from the base (object and pages are local now).
    block_on(async { cell.state.lock().await.tree = None });
    block_on(async {
        let mut st = cell.state.lock().await;
        assert!(ensure_tree(&inner, &cell, &mut st).await.unwrap());
    });
    assert_eq!(root_k(&cell), Some(3));
}

/// C-9.7 step 1: a listed checkpoint must equal its verified keyring entry
/// (`KeyringRule`); checkpoints below the position, or under an epoch below the first
/// obtainable one, are not candidates; objections push a checkpoint behind clean ones.
#[test]
fn checkpoint_choice() {
    let mut a = Env::new();
    let (_, info, _, _) = checkpointed(&mut a);
    let view = a.sp.view(std::slice::from_ref(&a.sp.owner_chain));
    let s = a.sp.space_id;
    let (c, disputed) =
        crate::checkpoint::choose(&s, &view, std::slice::from_ref(&info), 0, 0).unwrap();
    assert_eq!((c.len(), disputed), (1, false));
    assert_eq!(c[0].epoch, 0);
    // Below the verified position, or epoch below f: no candidate.
    assert!(
        crate::checkpoint::choose(&s, &view, std::slice::from_ref(&info), 3, 0)
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        crate::checkpoint::choose(&s, &view, std::slice::from_ref(&info), 0, 1)
            .unwrap()
            .0
            .is_empty()
    );
    // With objections only: disputed.
    let mut objected = info.clone();
    objected.objections = vec![fsync_proto::api::ObjectionInfo {
        seq: 3,
        account_id: a.acct.account_id,
    }];
    let (c, disputed) = crate::checkpoint::choose(&s, &view, &[objected], 0, 0).unwrap();
    assert_eq!((c.len(), disputed), (1, true));
    // A listing that differs from the verified entry.
    let mut lie = info.clone();
    lie.state_hash = fsync_proto::ids::Hash32([7; 32]);
    let r = crate::checkpoint::choose(&s, &view, &[lie], 0, 0);
    assert!(matches!(r, Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringRule));
    // A listed index that is not a checkpoint entry.
    let mut wrong = info;
    wrong.keyring_n = 1;
    let r = crate::checkpoint::choose(&s, &view, &[wrong], 0, 0);
    assert!(matches!(r, Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringRule));
}

/// C-9.7 case 3 / PT-8.8: a fresh replica whose first obtainable epoch is above 0 does not
/// replay the retained log from genesis; it starts from a checkpoint under an epoch it
/// holds, and without one it stays `KeyUnavailable` without applying anything.
#[test]
fn key_limited_replica_starts_from_checkpoint() {
    let mut a = Env::with(|acct, sp| {
        sp.push_epoch(
            acct,
            crate::testing::fixtures::EpochSpec {
                recipients: vec![acct.primary_recipient()],
                new_mount: true,
                bridge: Some(vec![acct.primary_recipient()]),
                ..Default::default()
            },
        );
    });
    let (_, info, object, pages) = checkpointed(&mut a);
    let r3 = a.serve(a.next(3));
    let k1 = a.keys(1);
    for with_checkpoint in [false, true] {
        let t = ScriptedTransport::new();
        let (inner, id) = a.sp.inner_with_view_t(&a.acct, t.clone());
        inner.api.sessions.install_for_test("tok", [5; 32]);
        // Only epoch 1 is obtainable: f = 1.
        id.akeys.borrow_mut().clear();
        inner.sek_cache.borrow_mut().clear();
        inner
            .sek_cache
            .borrow_mut()
            .insert((a.sp.space_id, 1), k1.clone());
        assert_eq!(
            Deriver::new(&inner).first_obtainable(&a.sp.space_id),
            Some(1)
        );
        let cell = inner.space_cell(&a.sp.space_id).unwrap();
        let view = cell.view().unwrap();
        let summary = fsync_proto::api::SpaceSummary {
            inventory_at: None,
            space_id: a.sp.space_id,
            namespace: "org.example.app".into(),
            owner: a.acct.account_id,
            parent: None,
            role: fsync_proto::keyring::Role::Owner,
            checkpointer: true,
            seq: 3,
            head: r3.1,
            keyring_n: view.state.len() - 1,
            keyring_hash: view.state.head_hash(),
            oldest_seq: 1,
            region: "default".into(),
        };
        t.expect(
            Method::Get,
            &format!("/v1/spaces/{}", a.sp.space_id.to_hex()),
            200,
            serde_json::to_vec(&summary).unwrap(),
        );
        let listed = if with_checkpoint {
            vec![info.clone()]
        } else {
            Vec::new()
        };
        t.expect(
            Method::Get,
            "/checkpoints",
            200,
            serde_json::to_vec(&fsync_proto::api::Checkpoints {
                checkpoints: listed,
                oldest_seq: 1,
            })
            .unwrap(),
        );
        if with_checkpoint {
            let obj_id = fsync_proto::ids::ChunkId(info.manifest_id.0);
            t.expect(
                Method::Post,
                "/chunks/read",
                200,
                chunk_reads(&[(obj_id, object.clone())]),
            );
            t.expect(Method::Post, "/chunks/read", 200, chunk_reads(&pages));
            t.expect(
                Method::Get,
                "/log?after=2",
                200,
                fsync_proto::log::log_record_bytes(r3.0, &r3.1, &r3.2),
            );
        }
        block_on(crate::sync_loop::catch_up(&inner, &cell)).unwrap();
        assert_eq!(t.pending(), 0);
        if with_checkpoint {
            assert_eq!(cell.rec().seq, 3);
            assert_eq!(cell.rec().base_seq, 2);
            assert_eq!(root_k(&cell), Some(3));
        } else {
            assert_eq!(cell.rec().seq, 0, "nothing replayed from genesis");
            assert_eq!(*cell.status.borrow(), SpaceStatus::KeyUnavailable);
        }
    }
}

#[test]
fn discard_metadata_requires_the_owner_tree_v2_and_a_non_root_node() {
    use fsync_tree::{Input, NoEffect, NodeId};

    let (server, owner, space) = crate::objects::tests::setup("owner@example.org");
    let (writer, peer) = crate::invites::tests::join(&server, &owner, &space, "writer@example.org");
    let decode = |copy: &crate::Space, node: NodeId, clear: bool, valid: bool| {
        let cell = copy.cell().unwrap();
        let view = cell.view().unwrap();
        let keys = Deriver::new(&copy.inner)
            .epoch_keys(&copy.id(), view.state.current_epoch().unwrap())
            .unwrap();
        let marker = (!clear).then(|| MetaValue::Bytes(vec![1; 16]).to_bytes());
        let meta = MetaOp {
            node,
            set: BTreeMap::from([
                (crate::trash::FIELD.into(), marker),
                (
                    "note".into(),
                    Some(MetaValue::Text("trip".into()).to_bytes()),
                ),
            ]),
        };
        let built = build_batch(
            &copy.id(),
            &view,
            &keys,
            &copy.inner.ready_identity().unwrap(),
            &cell.rec(),
            &[plain_meta(&meta)],
            1 << 20,
        )
        .unwrap();
        let ops = apply::decode_ops(
            &copy.inner,
            &copy.id(),
            &view,
            Some(&keys),
            &built.batch,
            cell.rec().seq + 1,
        )
        .unwrap();
        if valid {
            assert_eq!(ops[0].input, Input::Meta(meta));
            assert!(ops[0].event.is_none());
        } else {
            // No other field in the same operation may take effect.
            assert_eq!(ops[0].input, Input::Invalid(NoEffect::Malformed));
            assert!(matches!(ops[0].event, Some(Event::FaultyOp { .. })));
        }
    };
    let node = NodeId([7; 16]);
    for clear in [false, true] {
        decode(&space, node, clear, false);
    }
    block_on(space.enable_tree_v2()).unwrap();
    block_on(writer.flush()).unwrap();
    assert_eq!(
        peer.cell()
            .unwrap()
            .view()
            .unwrap()
            .state
            .current_policy()
            .min_engine[fsync_proto::op::TREE_ENGINE],
        2
    );
    for clear in [false, true] {
        decode(&space, ROOT, clear, false);
        decode(&peer, node, clear, false);
        decode(&space, node, clear, true);
    }
}
