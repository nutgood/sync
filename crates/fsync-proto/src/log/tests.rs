use super::*;
use crate::codec::keys_canonical;
use crate::ids::{MemberId, NodeTag};
use crate::json::hex_encode;
use crate::keyring::{KeyringBody, MemberBody, Role};
use crate::op::tests::e19_envelope;
use crate::op::{EnvelopeFields, OpPlain, PayloadBody, PayloadHeader, seal_op};
use crate::testutil::*;
use fsync_crypto::secret::SpaceEpochKey;

fn h(s: &str) -> String {
    s.to_string()
}

/// encoding E-19.5: Merkle leaves and roots over 1, 2 and 3 ops, and the empty root.
#[test]
fn e19_5_merkle() {
    let ops: Vec<OpEnvelope> = (0u8..3)
        .map(|i| e19_envelope(vec![0xab; 256], [i; 32]))
        .collect();
    let enc: Vec<Vec<u8>> = ops.iter().map(|o| o.to_cbor()).collect();
    for e in &enc {
        assert_eq!(e.len(), 464);
        assert_eq!(&e[..7], &[0xa8, 0x62, 0x63, 0x74, 0x59, 0x01, 0x00]);
    }
    let leaves: Vec<[u8; 32]> = enc.iter().map(|e| merkle_leaf(e)).collect();
    assert_eq!(
        hex_encode(&leaves[0]),
        h("abf60189ce958ea1476f8a04a872a1c14e4c45a4844463e6cdf49436bdb7458d")
    );
    assert_eq!(
        hex_encode(&leaves[1]),
        h("f188458e94469b69b8199dec46477d574f7df7f453551cfada61d77002d0ddf2")
    );
    assert_eq!(
        hex_encode(&leaves[2]),
        h("a1cca4bf1bf9f5f4096d3086fccc81376798de6ede0e7fea46d28201c4cdb4b3")
    );
    assert_eq!(merkle_root(&leaves[..1]), leaves[0]);
    assert_eq!(
        hex_encode(&merkle_root(&leaves[..2])),
        h("eabd79b2fbfb3cbd9635ee091527ce5508671c35b46b126a3b2bbe730a67031e")
    );
    assert_eq!(
        hex_encode(&merkle_root(&leaves)),
        h("a8fe503b35c86382c13726a3fe6f78f51ccad830800332375c214126e964db89")
    );
    assert_eq!(
        hex_encode(&merkle_root(&[])),
        h("bba09d458d679dec7853fd21dc77835bd9eac5b15193b72a4b0c29b970f9b84c")
    );
    assert_eq!(Batch::compute_root(&ops).0, merkle_root(&leaves));
    // RFC 6962 split: 3 leaves = node(node(l0, l1), l2); 5 leaves = node(MTH(4), l4)
    let l = |i: u8| [i; 32];
    let n = fsync_crypto::ids::merkle_node;
    assert_eq!(merkle_root(&[l(0), l(1), l(2)]), n(&n(&l(0), &l(1)), &l(2)));
    let four = merkle_root(&[l(0), l(1), l(2), l(3)]);
    assert_eq!(four, n(&n(&l(0), &l(1)), &n(&l(2), &l(3))));
    assert_eq!(
        merkle_root(&[l(0), l(1), l(2), l(3), l(4)]),
        n(&four, &l(4))
    );
}

/// encoding E-19.6: batch ID and head chain function vectors (E-10.3, E-10.4).
#[test]
fn e19_6_head() {
    let id = ids::batch_id(&[0xa0]);
    assert_eq!(
        hex_encode(&id.0),
        h("b69414d223462338aeaa402885082749777445861eea523e8229e6f31a6b6bc0")
    );
    let h1 = next_head(&HEAD_0, &id);
    assert_eq!(
        hex_encode(&h1.0),
        h("e84f4844762526d5c1c6223fefca89876ba902dd24ec968354cca0b641eef6b5")
    );
}

struct Fixture {
    o: Account,
    w: Account,
    r: Account,
    chains: Chains,
    space: Space,
}

fn fixture() -> Fixture {
    let o = Account::person(1);
    let w = Account::person(2);
    let r = Account::person(3);
    let chains = Chains::of(&[&o, &w, &r]);
    let recs = vec![
        o.record(Role::Owner, false),
        w.record(Role::Writer, false),
        r.record(Role::Reader, false),
    ];
    let mut space = Space::create(genesis_body(recs, None, 1), &o, &chains).unwrap();
    let wraps = crate::keyring::state::tests::epoch_wraps(&space.state);
    space
        .apply(
            KeyringBody::Epoch(epoch_body(0, wraps, None, None, None)),
            &o,
            &chains,
        )
        .unwrap();
    Fixture {
        o,
        w,
        r,
        chains,
        space,
    }
}

fn tree_op(space: &SpaceId, epoch: u32) -> OpEnvelope {
    let k = SpaceEpochKey::from_bytes([epoch as u8; 32]).op_key();
    seal_op(
        &k,
        space,
        EnvelopeFields {
            epoch,
            plain: OpPlain::Tree,
            suite: 1,
            version: 1,
            node_tag: NodeTag([5; 32]),
        },
        &PayloadHeader::tree(crate::op::OpKind::Tree),
        &PayloadBody::Tree(crate::codec::Raw::of(&1u64)),
    )
    .unwrap()
}

fn batch(
    f: &Fixture,
    a: &Account,
    ops: Vec<OpEnvelope>,
    device_seq: u64,
    seen: (u64, Head),
) -> Batch {
    let mut b = Batch {
        ops,
        sig: Bytes::default(),
        root: Hash32::default(),
        suite: 1,
        seen_seq: seen.0,
        space_id: f.space.state.space_id(),
        device_id: a.dev.id,
        seen_head: seen.1,
        account_id: a.id,
        device_seq,
        keyring_len: f.space.state.len(),
    };
    b.set_root();
    b.sign_deterministic(&a.dev.sig);
    b
}

fn key_for<'a>(
    f: &'a Fixture,
) -> impl FnOnce(&AccountId, &DeviceId, u32) -> Result<SigPublicKey, BatchError> + 'a {
    move |acc, dev, _kl| {
        let st = f
            .chains
            .0
            .get(acc)
            .ok_or(BatchError::Signer(SignerError::UnknownAccount))?;
        if !st.device_current(dev) {
            return Err(BatchError::Signer(SignerError::DeviceNotValid));
        }
        Ok(st.device(dev).unwrap().dsig_public.clone())
    }
}

/// encoding E-10.1 / E-21.3: a valid batch verifies; signed body excludes ops and sig; ID
/// over the full encoding.
#[test]
fn batch_verify_ok() {
    assert!(keys_canonical(Batch::KEYS));
    let f = fixture();
    let s = f.space.state.space_id();
    let b = batch(
        &f,
        &f.w,
        vec![tree_op(&s, 0), tree_op(&s, 0)],
        1,
        (0, HEAD_0),
    );
    let bytes = b.to_cbor();
    let v = verify_batch_static(&bytes, &s, 1, key_for(&f)).unwrap();
    assert_eq!(v, b);
    assert_eq!(v.to_cbor(), bytes);
    assert_eq!(b.signed_body()[0], 0xa9);
    assert_eq!(
        b.signing_input(),
        [b"fsync batch v1".as_slice(), &b.signed_body()].concat()
    );
    assert_eq!(b.id(), ids::batch_id(&bytes));
    f.space.state.check_batch_author(&v).unwrap();
    check_epoch(&f.space.state, &v).unwrap();
    // log records
    let rec = LogRecord {
        seq: 1,
        head: next_head(&HEAD_0, &b.id()),
        batch: b.clone(),
    };
    let rb = rec.to_cbor();
    assert_eq!(from_slice::<LogRecord>(&rb).unwrap(), rec);
    let (seq, head, raw) = split_log_record(&rb).unwrap();
    assert_eq!((seq, head, raw), (1, rec.head, bytes.as_slice()));
    assert_eq!(log_record_bytes(1, &rec.head, raw), rb);
    assert_eq!(check_head(&HEAD_0, raw, &rec.head), Ok(rec.head));
    assert_eq!(
        check_head(&HEAD_0, raw, &HEAD_0),
        Err(LogCheckError::HeadChain)
    );
}

/// encoding E-10.1 / E-2.8 / E-2.9 item 1: L1 failures are Malformed; space, suite,
/// signature and signer failures are distinguished.
#[test]
fn batch_verify_failures() {
    let f = fixture();
    let s = f.space.state.space_id();
    let good = batch(&f, &f.w, vec![tree_op(&s, 0)], 1, (0, HEAD_0));
    let run = |b: &Batch| verify_batch_static(&b.to_cbor(), &s, 1, key_for(&f));
    // wrong root
    let mut x = good.clone();
    x.root = Hash32([1; 32]);
    x.sign_deterministic(&f.w.dev.sig);
    assert!(matches!(run(&x), Err(BatchError::Malformed(_))));
    // empty ops
    let mut x = good.clone();
    x.ops.clear();
    x.set_root();
    x.sign_deterministic(&f.w.dev.sig);
    assert!(matches!(run(&x), Err(BatchError::Malformed(_))));
    // op suite differs from the batch suite
    let mut x = good.clone();
    x.ops[0].suite = 2;
    x.set_root();
    x.sign_deterministic(&f.w.dev.sig);
    assert!(matches!(run(&x), Err(BatchError::Malformed(_))));
    // keyring_len < 2, device_seq 0, seen_head with seen_seq 0
    for m in 0..3 {
        let mut x = good.clone();
        match m {
            0 => x.keyring_len = 1,
            1 => x.device_seq = 0,
            _ => x.seen_head = Head([1; 32]),
        }
        x.sign_deterministic(&f.w.dev.sig);
        assert!(matches!(run(&x), Err(BatchError::Malformed(_))), "{m}");
    }
    // another space
    assert_eq!(
        verify_batch_static(&good.to_cbor(), &SpaceId([9; 16]), 1, key_for(&f)),
        Err(BatchError::WrongSpace)
    );
    // below min_suite
    assert_eq!(
        verify_batch_static(&good.to_cbor(), &s, 2, key_for(&f)),
        Err(BatchError::Suite)
    );
    // tampered signature / field
    let mut x = good.clone();
    x.sig.0[40] ^= 1;
    assert_eq!(run(&x), Err(BatchError::BadSignature));
    let mut x = good.clone();
    x.device_seq = 2;
    assert_eq!(run(&x), Err(BatchError::BadSignature));
    // a signature by another device of the right account
    let mut x = good.clone();
    x.sign_deterministic(&f.o.dev.sig);
    assert_eq!(run(&x), Err(BatchError::BadSignature));
    // unknown signer
    let stranger = Account::person(9);
    let x = batch(&f, &stranger, vec![tree_op(&s, 0)], 1, (0, HEAD_0));
    assert_eq!(
        run(&x),
        Err(BatchError::Signer(SignerError::UnknownAccount))
    );
    // larger than 1 MiB
    let big = vec![0u8; MAX_BATCH_BYTES + 1];
    assert_eq!(
        verify_batch_static(&big, &s, 1, key_for(&f)),
        Err(BatchError::TooLarge)
    );
    // a reader is not a writer (spec 6.4 step 2 / 6.5 step 3)
    let x = batch(&f, &f.r, vec![tree_op(&s, 0)], 1, (0, HEAD_0));
    let v = run(&x).unwrap();
    assert_eq!(
        f.space.state.check_batch_author(&v),
        Err(BatchError::NotWriter)
    );
    // trailing byte / truncation
    let mut b = good.to_cbor();
    b.push(0);
    assert!(matches!(
        verify_batch_static(&b, &s, 1, key_for(&f)),
        Err(BatchError::Malformed(_))
    ));
    let b = good.to_cbor();
    assert!(matches!(
        verify_batch_static(&b[..b.len() - 3], &s, 1, key_for(&f)),
        Err(BatchError::Malformed(_))
    ));
}

/// spec 6.4 steps 2-3 and 6.5 steps 4-6, spec 4.4: stateful checks.
#[test]
fn stateful_checks() {
    let mut f = fixture();
    let s = f.space.state.space_id();
    let b1 = batch(&f, &f.w, vec![tree_op(&s, 0)], 1, (0, HEAD_0));
    // 6.4 step 2
    assert_eq!(check_keyring_current(&b1, 2), Ok(()));
    assert_eq!(
        check_keyring_current(&b1, 3),
        Err(LogCheckError::StaleKeyring { expected: 3 })
    );
    // 6.4 step 3 / 6.5 step 5
    assert_eq!(check_device_seq(&b1, None, false), Ok(()));
    assert_eq!(check_device_seq(&b1, Some(0), false), Ok(()));
    assert_eq!(
        check_device_seq(&b1, Some(1), false),
        Err(LogCheckError::DeviceSeq { last: 1 })
    );
    let mut b5 = b1.clone();
    b5.device_seq = 5;
    assert_eq!(
        check_device_seq(&b5, None, false),
        Err(LogCheckError::DeviceSeq { last: 0 })
    );
    assert_eq!(check_device_seq(&b5, None, true), Ok(()));
    // the sequence never stalls at u64::MAX
    let mut bmax = b1.clone();
    bmax.device_seq = u64::MAX;
    assert_eq!(check_device_seq(&bmax, None, true), Ok(()));
    assert_eq!(
        check_device_seq(&bmax, Some(u64::MAX), false),
        Err(LogCheckError::DeviceSeq { last: u64::MAX })
    );
    assert_eq!(check_device_seq(&bmax, Some(u64::MAX - 1), false), Ok(()));
    // 6.5 step 6
    let h1 = next_head(&HEAD_0, &b1.id());
    let heads = |q: u64| match q {
        1 => Some(h1),
        _ => None,
    };
    assert_eq!(check_seen(&b1, 1, heads), Ok(()));
    let b2 = batch(&f, &f.w, vec![tree_op(&s, 0)], 2, (1, h1));
    assert_eq!(check_seen(&b2, 2, heads), Ok(()));
    assert_eq!(check_seen(&b2, 1, heads), Err(LogCheckError::SeenHead));
    let bad = batch(&f, &f.w, vec![tree_op(&s, 0)], 2, (1, Head([3; 32])));
    assert_eq!(check_seen(&bad, 2, heads), Err(LogCheckError::SeenHead));
    // unknown head (truncated): skipped
    assert_eq!(check_seen(&bad, 2, |_| None), Ok(()));
    // spec 4.4: every op uses the newest epoch at keyring_len
    let old = batch(&f, &f.w, vec![tree_op(&s, 1)], 1, (0, HEAD_0));
    assert_eq!(check_epoch(&f.space.state, &old), Err(LogCheckError::Epoch));
    // a keyring prefix beyond the known keyring is not clamped to the newest epoch
    let mut ahead = b1.clone();
    ahead.keyring_len = f.space.state.len() + 1;
    assert_eq!(
        check_epoch(&f.space.state, &ahead),
        Err(LogCheckError::Epoch)
    );
    // 6.5 step 4 anchors: an entry anchored at log seq 2 (after batches 1, 2)
    f.space.log_seq = 2;
    f.space.log_head = Head([2; 32]);
    let rec = f.w.record(Role::Admin, false);
    let o = Account::person(1);
    f.space
        .apply(
            KeyringBody::Member(MemberBody::Change { record: rec }),
            &o,
            &f.chains,
        )
        .unwrap();
    // batch 3 signed against keyring_len 2 omits entry 2 (anchored at 2 < 3) → violation
    assert_eq!(
        check_anchors(&f.space.state, &b2, 3),
        Err(LogCheckError::KeyringAnchor)
    );
    // batch 2 at seq 2 with keyring_len 2: entry 2 anchored at 2 >= 2 → fine
    assert_eq!(check_anchors(&f.space.state, &b2, 2), Ok(()));
    // a batch claiming keyring_len 3 at seq 2: entry 2 anchored at 2 is not < 2 → violation
    let mut b3 = b2.clone();
    b3.keyring_len = 3;
    assert_eq!(
        check_anchors(&f.space.state, &b3, 2),
        Err(LogCheckError::KeyringAnchor)
    );
    assert_eq!(check_anchors(&f.space.state, &b3, 3), Ok(()));
    let _ = MemberId::from(f.r.id);
}
