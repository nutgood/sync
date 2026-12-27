//! Tamper tests (C-20.4; spec 2.3, 6.5, 7.3, 4.2 MUSTs): a malicious server rewrites what
//! verifier C is served; C detects it, raises exactly one `Tamper` event naming the check,
//! faults the space, applies no later batch, and keeps serving its last verified state.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use fsync_client::{
    DeviceId, Error, Event, KeyChoice, MetaValue, Role, Space, SpaceId, SpaceStatus, TamperCheck,
};
use fsync_crypto::secret::KeySeed;
use fsync_crypto::sig::SigKeyPair;
use fsync_e2e::net::{
    Edit, ForkView, mutate_chain_entries, mutate_keyring_entries, mutate_log_records_raw,
    mutate_rt_batches, non_minimal_uint, parse_entries,
};
use fsync_e2e::{Action, DeviceOpts, Matcher, TestDevice, TestEnv, calls, run_local};
use fsync_proto::api::ChunkRead;
use fsync_proto::chain::ChainEntry;
use fsync_proto::codec::{Encode, from_seq, from_slice};
use fsync_proto::ids::{ChunkId, Hash32, keyring_entry_hash};
use fsync_proto::keyring::{KeyringBody, KeyringEntry, MemberBody};
use fsync_proto::log::Batch;

use crate::sharing::{invite_and_join, wait_read};
use crate::util::{data, put, read};

const DAY: Duration = Duration::from_secs(86_400);

/// A verifier that syncs only when the test flushes it (no run loop, no realtime), so
/// every manipulated response is deterministic.
fn verifier_opts() -> DeviceOpts {
    DeviceOpts {
        realtime: false,
        run: false,
        ..DeviceOpts::default()
    }
}

/// Writer A (Alice, owner), writer B (Bob), verifier C (Carol, reader).
struct Fx {
    env: TestEnv,
    a: TestDevice,
    b: TestDevice,
    c: TestDevice,
    s: Space,
    sid: SpaceId,
    /// Every keyring entry C was served, by index (raw bytes).
    c_keyring: Rc<RefCell<BTreeMap<u32, Vec<u8>>>>,
}

async fn fixture() -> Fx {
    let env = TestEnv::default_env().await;
    let a = env
        .account(&env.person("alice@example.org"), "A", DeviceOpts::default())
        .await;
    let b = env
        .account(&env.person("bob@example.org"), "B", DeviceOpts::default())
        .await;
    let c = env
        .account(&env.person("carol@example.org"), "C", verifier_opts())
        .await;
    let c_keyring: Rc<RefCell<BTreeMap<u32, Vec<u8>>>> = Default::default();
    let k2 = c_keyring.clone();
    c.net
        .on_http(Matcher::call(calls::KEYRING_GET), move |_, resp| {
            if resp.status == 200 {
                for e in parse_entries(&resp.body) {
                    if let Ok(k) = from_slice::<KeyringEntry>(&e) {
                        k2.borrow_mut().insert(k.n, e);
                    }
                }
            }
            Action::Keep
        });
    env.advance(31 * DAY);
    let s = a.sync.space("tamper").await.expect("space");
    put(&s, "/base.txt", b"verified before").await;
    a.flush().await;
    let sid = invite_and_join(&a, &s, "/", &b, Role::Writer, "/base.txt").await;
    invite_and_join(&a, &s, "/", &c, Role::Reader, "/base.txt").await;
    b.flush().await;
    c.flush().await;
    Fx {
        env,
        a,
        b,
        c,
        s,
        sid,
        c_keyring,
    }
}

impl Fx {
    /// A writes `n` files, one batch each, and returns the true seqs they committed at.
    async fn a_writes(&self, tag: &str, n: usize) -> Vec<u64> {
        write_batches(&self.a, &self.s, tag, n).await
    }

    async fn b_writes(&self, tag: &str, n: usize) -> Vec<u64> {
        let bs = self.b.sync.space_by_id(self.sid).await.unwrap();
        write_batches(&self.b, &bs, tag, n).await
    }
}

async fn write_batches(d: &TestDevice, s: &Space, tag: &str, n: usize) -> Vec<u64> {
    let mut seqs = Vec::new();
    for i in 0..n {
        put(
            s,
            &format!("/{tag}-{i}.txt"),
            format!("{tag} {i}").as_bytes(),
        )
        .await;
        d.flush().await;
        seqs.push(d.sync.debug_state(s.id()).await.unwrap().seq);
    }
    seqs
}

/// C-20.4 common assertions on the fixture's verifier C (writer A, probe `/base.txt`).
async fn assert_tamper(fx: &mut Fx, checks: &[TamperCheck]) -> TamperCheck {
    let Fx { c, a, s, sid, .. } = fx;
    assert_tamper_on(
        c,
        a,
        s,
        *sid,
        checks,
        Some(("/base.txt", b"verified before")),
    )
    .await
}

/// C-20.4 common assertions: exactly one `Tamper` event naming one of `checks`, the space
/// faulted, a later genuine batch of `writer` (in `ws`, the writer's handle of `sid`) not
/// applied by `verifier`, and local reads of the last verified state (`probe`, when the
/// verifier had verified anything) still working.
async fn assert_tamper_on(
    verifier: &mut TestDevice,
    writer: &TestDevice,
    ws: &Space,
    sid: SpaceId,
    checks: &[TamperCheck],
    probe: Option<(&str, &[u8])>,
) -> TamperCheck {
    let _ = verifier.try_flush().await;
    let ev = verifier
        .wait_event(|e| matches!(e, Event::Tamper { .. }))
        .await;
    let Event::Tamper { report, .. } = ev else {
        unreachable!()
    };
    assert!(
        checks.contains(&report.check),
        "expected one of {checks:?}, got {report:?}"
    );
    let cs = verifier.sync.space_by_id(sid).await.unwrap();
    assert!(
        matches!(cs.status(), SpaceStatus::Faulted(_)),
        "the space is faulted: {:?}",
        cs.status()
    );
    let before = verifier.sync.debug_state(sid).await.unwrap();
    // A later genuine batch is not applied.
    let later = format!("/after-fault-{}.txt", verifier.label);
    put(ws, &later, b"genuine but later").await;
    writer.flush().await;
    let _ = verifier.try_flush().await;
    let _ = verifier.try_flush().await;
    assert_eq!(
        verifier.sync.debug_state(sid).await.unwrap().seq,
        before.seq
    );
    assert!(read(&cs, &later).await.is_none());
    // Exactly once.
    let more = verifier
        .drain_events()
        .into_iter()
        .filter(|e| matches!(e, Event::Tamper { .. }))
        .count();
    assert_eq!(more, 0, "one Tamper event");
    // The last verified state is still readable.
    if let Some((path, bytes)) = probe {
        assert_eq!(read(&cs, path).await.as_deref(), Some(bytes));
    }
    report.check
}

fn edit_batch(f: impl Fn(&mut Batch) + 'static) -> fsync_e2e::net::BatchRewrite {
    Box::new(move |bytes| {
        let mut b: Batch = from_slice(bytes).expect("genuine batch");
        f(&mut b);
        b.to_cbor()
    })
}

/// C-20.4 T-01 `forged_op_bytes`: spec 6.5 step 2 (Merkle root over the ops).
#[test]
fn forged_op_bytes() {
    run_local(async {
        let mut fx = fixture().await;
        let seqs = fx.a_writes("t01", 1).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::Rewrite(
                seqs[0],
                edit_batch(|b| b.ops[0].ct.0[40] ^= 1),
            )],
        );
        assert_tamper(&mut fx, &[TamperCheck::MerkleRoot]).await;
    });
}

/// C-20.4 T-01b `forged_op_bytes_realtime`: the same manipulation on a realtime `BATCHES`
/// push.
#[test]
fn forged_op_bytes_realtime() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let a = env
            .account(&env.person("alice@example.org"), "A", DeviceOpts::default())
            .await;
        let mut c = env
            .second_device(&a, "C", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s = a.sync.space("rt").await.unwrap();
        put(&s, "/base.txt", b"verified before").await;
        a.flush().await;
        let sid = s.id();
        assert_eq!(wait_read(&c, sid, "/base.txt").await, b"verified before");
        // C is subscribed; the next push is forged.
        let heads = c.net.heads();
        let mut done = false;
        c.net.on_rt_in(move |frame| {
            if !done
                && mutate_rt_batches(&heads, frame, |recs| {
                    let mut b: Batch = from_slice(&recs[0].batch).unwrap();
                    b.ops[0].ct.0[40] ^= 1;
                    recs[0].batch = b.to_cbor();
                })
            {
                done = true;
            }
            Action::Keep
        });
        put(&s, "/pushed.txt", b"forged in flight").await;
        a.flush().await;
        assert_tamper_on(
            &mut c,
            &a,
            &s,
            sid,
            &[TamperCheck::MerkleRoot],
            Some(("/base.txt", b"verified before")),
        )
        .await;
        let cs = c.sync.space_by_id(sid).await.unwrap();
        assert!(read(&cs, "/pushed.txt").await.is_none());
    });
}

/// C-20.4 T-02 `forged_signature`: spec 6.5 step 2 (batch signature).
#[test]
fn forged_signature() {
    run_local(async {
        let mut fx = fixture().await;
        let seqs = fx.a_writes("t02", 1).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::Rewrite(seqs[0], edit_batch(|b| b.sig.0[100] ^= 1))],
        );
        assert_tamper(&mut fx, &[TamperCheck::BatchSignature]).await;
    });
}

/// C-20.4 T-03 `altered_head`: spec 6.5 step 1 (head chain), no re-chaining.
#[test]
fn altered_head() {
    run_local(async {
        let mut fx = fixture().await;
        let seqs = fx.a_writes("t03", 1).await;
        let k = seqs[0];
        fx.c.net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                mutate_log_records_raw(resp, |recs| {
                    for r in recs.iter_mut().filter(|r| r.seq == k) {
                        r.head.0[0] ^= 1;
                    }
                });
                Action::Keep
            });
        assert_tamper(&mut fx, &[TamperCheck::HeadChain]).await;
    });
}

/// C-20.4 T-04 `reordered_same_device`: spec 6.5 step 5 (`device_seq` order).
#[test]
fn reordered_same_device() {
    run_local(async {
        let mut fx = fixture().await;
        let seqs = fx.a_writes("t04", 2).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::Swap(seqs[0], seqs[1])],
        );
        assert_tamper(&mut fx, &[TamperCheck::DeviceSeq]).await;
    });
}

/// A and B both sign with `seen_seq = s`: A's append is held until B's committed.
/// Returns `(s+1 = B's, s+2 = A's)`.
async fn concurrent_writes(fx: &Fx) -> (u64, u64) {
    let mut gate = fx.a.net.hold(Matcher::call(calls::LOG_APPEND));
    // Use the staged route so A can commit with an older seen_seq. A
    // conditional compact append would be re-signed after B's commit.
    put(&fx.s, "/concurrent-a.txt", &data("concurrent A", 300_000)).await;
    let a = fx.a.sync.clone();
    let h = tokio::task::spawn_local(async move { a.flush().await });
    gate.arrived().await;
    let b_seqs = fx.b_writes("concurrent-b", 1).await;
    gate.release();
    h.await.unwrap().expect("A flush");
    fx.a.flush().await;
    let a_seq = fx.a.sync.debug_state(fx.sid).await.unwrap().seq;
    assert_eq!(a_seq, b_seqs[0] + 1);
    (b_seqs[0], a_seq)
}

/// C-20.4 T-05 `forked_view`: spec 6.5 step 6 (`seen_head` from the real chain does not
/// match the forked view), then the real log does not extend the forked pin.
#[test]
fn forked_view() {
    run_local(async {
        let mut fx = fixture().await;
        let (k1, k2) = concurrent_writes(&fx).await;
        let view = ForkView::install(&fx.c.net, fx.sid, k1, vec![Edit::Swap(k1, k2)]);
        fx.c.flush().await;
        assert_eq!(
            fx.c.sync.debug_state(fx.sid).await.unwrap().seq,
            k2,
            "C pinned the fork"
        );
        assert_ne!(
            view.served_head(k2),
            Some(fx.a.sync.debug_state(fx.sid).await.unwrap().head)
        );
        // A writes again; its seen_head is the real head.
        fx.a_writes("t05", 1).await;
        assert_tamper(&mut fx, &[TamperCheck::SeenHead]).await;

        // Restart C with the rules off: the real log does not extend its pin.
        let sid = fx.sid;
        let stopped = fx.c.stop().await;
        stopped.net.clear_rules();
        let mut c = stopped.start(&fx.env).await;
        c.sync.clear_fault(sid).await.unwrap();
        let _ = c.try_flush().await;
        let ev = c.wait_event(|e| matches!(e, Event::Tamper { .. })).await;
        let Event::Tamper { report, .. } = ev else {
            unreachable!()
        };
        // C-9.4: the real record after the forked pin does not chain from it (`HeadChain`);
        // a real record or summary at the pinned seq is `NotExtending` (Implementation note
        // e2e-3).
        assert!(
            matches!(
                report.check,
                TamperCheck::NotExtending | TamperCheck::HeadChain
            ),
            "{report:?}"
        );
    });
}

/// C-20.4 T-06 `cut_in_middle`: a record dropped from the middle (spec 6.5 steps 5/6).
#[test]
fn cut_in_middle() {
    run_local(async {
        let mut fx = fixture().await;
        let seqs = fx.b_writes("t06", 2).await;
        ForkView::install(&fx.c.net, fx.sid, seqs[0], vec![Edit::Drop(seqs[0])]);
        assert_tamper(&mut fx, &[TamperCheck::DeviceSeq, TamperCheck::SeenHead]).await;
    });
}

/// C-20.4 T-07 `rolled_back_log`: a server position below the pinned seq.
#[test]
fn rolled_back_log() {
    run_local(async {
        let mut fx = fixture().await;
        let mut seq = fx.c.sync.debug_state(fx.sid).await.unwrap().seq;
        if seq < 10 {
            fx.a_writes("t07", (10 - seq) as usize).await;
        }
        fx.c.flush().await;
        seq = fx.c.sync.debug_state(fx.sid).await.unwrap().seq;
        assert!(seq >= 10);
        let back = seq - 2;
        fx.c.net
            .on_http(Matcher::call(calls::SPACE_GET), move |_, resp| {
                if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                    v["seq"] = serde_json::json!(back);
                    resp.body = serde_json::to_vec(&v).unwrap();
                }
                Action::Keep
            });
        fx.c.net.on_http(Matcher::call(calls::LOG_GET), |_, resp| {
            if resp.status == 200 {
                resp.body.clear();
            }
            Action::Keep
        });
        assert_tamper(&mut fx, &[TamperCheck::LogRollback]).await;
    });
}

/// Injects `entry` at the end of C's keyring view (summary and `GET .../keyring`).
fn inject_keyring_entry(c: &TestDevice, entry: Vec<u8>, n: u32) {
    let hash = keyring_entry_hash(&entry);
    let e2 = entry.clone();
    c.net
        .on_http(Matcher::call(calls::KEYRING_GET), move |_, resp| {
            mutate_keyring_entries(resp, |es| es.push(e2.clone()));
            Action::Keep
        });
    c.net
        .on_http(Matcher::call(calls::SPACE_GET), move |_, resp| {
            if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                v["keyring_n"] = serde_json::json!(n);
                v["keyring_hash"] = serde_json::json!(hash.to_hex());
                resp.body = serde_json::to_vec(&v).unwrap();
            }
            Action::Keep
        });
}

/// This device's ID.
fn device_of(d: &TestDevice) -> DeviceId {
    match d.sync.account_status() {
        fsync_client::AccountStatus::Ready { device_id, .. } => device_id,
        s => panic!("{s:?}"),
    }
}

/// C-20.4 T-08 `keyring_entry_by_non_admin`: spec 7.3 (only admins sign member entries).
#[test]
fn keyring_entry_by_non_admin() {
    run_local(async {
        let mut fx = fixture().await;
        let st = fx.c.sync.debug_state(fx.sid).await.unwrap();
        let entries = fx.c_keyring.borrow().clone();
        let (&last_n, last) = entries.iter().next_back().unwrap();
        // A member entry (a copy of Carol's add), re-signed by writer B's device.
        let template = entries
            .values()
            .map(|e| from_slice::<KeyringEntry>(e).unwrap())
            .find(|e| matches!(&e.body, KeyringBody::Member(MemberBody::Add(_))))
            .expect("a member entry");
        let seed = fx.b.sync.debug_device_secret_keys().expect("B's key");
        let key = SigKeyPair::from_seed(&KeySeed::from_bytes(seed));
        let mut forged = KeyringEntry {
            n: last_n + 1,
            sig: Default::default(),
            body: template.body.clone(),
            prev: Hash32(keyring_entry_hash(last).0),
            suite: 1,
            log_seq: st.seq,
            log_head: st.head,
            space_id: fx.sid,
            device_id: device_of(&fx.b),
            account_id: fx.b.account(),
        };
        forged.sign(&key).unwrap();
        inject_keyring_entry(&fx.c, forged.to_cbor(), last_n + 1);
        assert_tamper(&mut fx, &[TamperCheck::KeyringAuthority]).await;
    });
}

/// C-20.4 T-09 `keyring_tamper`: four sub-cases on fresh or pinned verifiers.
#[test]
fn keyring_tamper() {
    run_local(async {
        let fx = fixture().await;
        let sid = fx.sid;
        // Four more verifiers (Carol's devices holding her primary key).
        let mut vs = Vec::new();
        for i in 0..4 {
            vs.push(
                fx.env
                    .second_device(&fx.c, &format!("C{i}"), verifier_opts(), KeyChoice::Primary)
                    .await,
            );
        }
        // (a) A body byte flipped → KeyringSignature (fresh verifier).
        vs[0]
            .net
            .on_http(Matcher::call(calls::KEYRING_GET), |_, resp| {
                mutate_keyring_entries(resp, |es| {
                    for e in es.iter_mut() {
                        let mut k: KeyringEntry = from_slice(e).unwrap();
                        if let KeyringBody::Epoch(ep) = &mut k.body {
                            ep.dk_wrap[30] ^= 1;
                            *e = k.to_cbor();
                            break;
                        }
                    }
                });
                Action::Keep
            });
        // (b) An entry dropped → KeyringChain (fresh verifier).
        vs[1]
            .net
            .on_http(Matcher::call(calls::KEYRING_GET), |_, resp| {
                mutate_keyring_entries(resp, |es| {
                    if es.len() > 3 {
                        es.remove(2);
                    }
                });
                Action::Keep
            });
        let _ = vs[0].try_flush().await;
        let _ = vs[1].try_flush().await;
        for (i, want) in [
            (0, TamperCheck::KeyringSignature),
            (1, TamperCheck::KeyringChain),
        ] {
            let d = &mut vs[i];
            let _ = d.sync.space_by_id(sid).await;
            // A fresh verifier: nothing verified to read back.
            let got = assert_tamper_on(d, &fx.a, &fx.s, sid, &[want], None).await;
            assert_eq!(got, want, "sub-case {i}");
        }
        // (c), (d): pinned verifiers, then a new entry is appended.
        for d in &vs[2..] {
            let _ = d.sync.space_by_id(sid).await.unwrap();
            d.flush().await;
        }
        vs[2]
            .net
            .on_http(Matcher::call(calls::KEYRING_GET), |_, resp| {
                if resp.status == 200 {
                    resp.body.clear();
                }
                Action::Keep
            });
        vs[3]
            .net
            .on_http(Matcher::call(calls::KEYRING_GET), |_, resp| {
                mutate_keyring_entries(resp, |es| {
                    if let Some(first) = es.first_mut() {
                        let mut k: KeyringEntry = from_slice(first).unwrap();
                        k.sig.0[50] ^= 1;
                        *first = k.to_cbor();
                    }
                });
                Action::Keep
            });
        fx.s.share(
            "/",
            crate::sharing::opts(
                "dave@example.org",
                Role::Reader,
                true,
                fsync_client::Delivery::SelfDelivered,
            ),
        )
        .await
        .unwrap();
        for (i, want) in [
            (2, TamperCheck::KeyringRollback),
            (3, TamperCheck::KeyringFork),
        ] {
            let d = &mut vs[i];
            let got = assert_tamper_on(
                d,
                &fx.a,
                &fx.s,
                sid,
                &[want],
                Some(("/base.txt", b"verified before")),
            )
            .await;
            assert_eq!(got, want, "sub-case {i}");
        }
    });
}

/// C-20.4 T-10 `removed_writer_after_removal`: spec 6.5 step 4 (a batch signed against a
/// keyring before W's removal, served after the removal's anchor).
#[test]
fn removed_writer_after_removal() {
    run_local(async {
        let mut fx = fixture().await;
        let bs = fx.b.sync.space_by_id(fx.sid).await.unwrap();
        let w = bs
            .debug_sign_batch_without_sending(vec![(
                fsync_tree::ROOT,
                "w".into(),
                Some(MetaValue::Bool(true)),
            )])
            .await
            .expect("pre-signed");
        fx.s.remove_member(fx.b.account()).await.expect("remove W");
        fx.a.flush().await;
        fx.c.flush().await;
        let seq = fx.c.sync.debug_state(fx.sid).await.unwrap().seq;
        // A record after the removal anchors the injection point.
        let seqs = fx.a_writes("t10", 1).await;
        let _ = seq;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::InsertAfter(seqs[0], w)],
        );
        assert_tamper(&mut fx, &[TamperCheck::KeyringAnchor]).await;
    });
}

/// C-20.4 T-11 `replay_from_other_space`: a genuine batch of space Y injected into X.
#[test]
fn replay_from_other_space() {
    run_local(async {
        let mut fx = fixture().await;
        let y = fx.a.sync.create_space("other").await.unwrap();
        fx.a.flush().await;
        let yb = y
            .debug_sign_batch_without_sending(vec![(
                fsync_tree::ROOT,
                "y".into(),
                Some(MetaValue::Int(1)),
            )])
            .await
            .unwrap();
        let seqs = fx.a_writes("t11", 1).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::InsertAfter(seqs[0], yb)],
        );
        assert_tamper(&mut fx, &[TamperCheck::WrongSpace]).await;
    });
}

/// C-20.4 T-12 `removed_device_batch`: spec 6.5 step 2 / C-6.7 (the device was removed
/// before the batch's position).
#[test]
fn removed_device_batch() {
    run_local(async {
        let mut fx = fixture().await;
        let a2 = fx
            .env
            .second_device(&fx.a, "A2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s2 = a2.sync.space_by_id(fx.sid).await.unwrap();
        a2.flush().await;
        let pre = s2
            .debug_sign_batch_without_sending(vec![(
                fsync_tree::ROOT,
                "d2".into(),
                Some(MetaValue::Bool(false)),
            )])
            .await
            .unwrap();
        let d2_key = SigKeyPair::from_seed(&KeySeed::from_bytes(
            a2.sync.debug_device_secret_keys().expect("D2 key"),
        ));
        fx.a.sync
            .devices()
            .revoke(device_of(&a2))
            .await
            .expect("revoke");
        fx.a.flush().await;
        fx.c.flush().await;
        // The batch claims the keyring after the account-key entry (L > the removal index):
        // signed with D2's key, as a holder of that key could (C-6.7 step 3).
        let st = fx.c.sync.debug_state(fx.sid).await.unwrap();
        let mut b: Batch = from_slice(&pre).unwrap();
        b.keyring_len = (st.keyring_n + 1) as u32;
        b.seen_seq = st.seq;
        b.seen_head = st.head;
        b.sign(&d2_key).unwrap();
        let seqs = fx.a_writes("t12", 1).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::InsertAfter(seqs[0], b.to_cbor())],
        );
        assert_tamper(&mut fx, &[TamperCheck::DeviceNotValid]).await;
    });
}

/// C-20.4 T-13 `account_chain_tamper`: account chain responses (spec 4.2).
#[test]
fn account_chain_tamper() {
    run_local(async {
        let fx = fixture().await;
        let alice = fx.a.account();
        let a2 = fx
            .env
            .second_device(&fx.a, "A2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        a2.flush().await;
        let s2 = a2.sync.space_by_id(fx.sid).await.unwrap();
        a2.flush().await;
        put(&s2, "/a2.txt", b"by A2").await;
        a2.flush().await;
        fx.c.flush().await;
        // Pinned verifiers for the rollback and fork cases.
        let mut pinned = Vec::new();
        for i in 0..2 {
            let d = fx
                .env
                .second_device(&fx.c, &format!("P{i}"), verifier_opts(), KeyChoice::Primary)
                .await;
            let _ = d.sync.space_by_id(fx.sid).await.unwrap();
            d.flush().await;
            pinned.push(d);
        }
        // (a) A signature byte flipped, seen by a fresh verifier → ChainSignature.
        let mut fresh = fx
            .env
            .second_device(&fx.c, "F", verifier_opts(), KeyChoice::Primary)
            .await;
        let a_hex = alice.to_hex();
        fresh
            .net
            .on_http(Matcher::call(calls::CHAIN_GET), move |req, resp| {
                if req.url.contains(&a_hex) {
                    mutate_chain_entries(resp, |es| {
                        if es.len() > 1 {
                            let mut e: ChainEntry = from_slice(&es[1]).unwrap();
                            e.sig.0[60] ^= 1;
                            es[1] = e.to_cbor();
                        }
                    });
                }
                Action::Keep
            });
        let _ = fresh.sync.space_by_id(fx.sid).await;
        assert_tamper_on(
            &mut fresh,
            &fx.a,
            &fx.s,
            fx.sid,
            &[TamperCheck::ChainSignature],
            None,
        )
        .await;

        // Alice's chain grows (A3); A3's batch needs it: (b) empty → ChainRollback,
        // (c) another entry at the pinned index → ChainFork.
        for (i, d) in pinned.iter().enumerate() {
            let a_hex = alice.to_hex();
            d.net
                .on_http(Matcher::call(calls::CHAIN_GET), move |req, resp| {
                    if req.url.contains(&a_hex) && req.url.contains("after=") {
                        if i == 0 {
                            resp.body.clear();
                        } else {
                            mutate_chain_entries(resp, |es| {
                                if let Some(first) = es.first_mut() {
                                    let mut e: ChainEntry = from_slice(first).unwrap();
                                    e.sig.0[60] ^= 1;
                                    *first = e.to_cbor();
                                }
                            });
                        }
                    }
                    Action::Keep
                });
        }
        let a3 = fx
            .env
            .second_device(&fx.a, "A3", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        a3.flush().await;
        let s3 = a3.sync.space_by_id(fx.sid).await.unwrap();
        a3.flush().await;
        put(&s3, "/a3.txt", b"by A3").await;
        a3.flush().await;
        for (d, want) in pinned
            .iter_mut()
            .zip([TamperCheck::ChainRollback, TamperCheck::ChainFork])
        {
            assert_tamper_on(
                d,
                &fx.a,
                &fx.s,
                fx.sid,
                &[want],
                Some(("/base.txt", b"verified before")),
            )
            .await;
        }
    });
}

/// C-20.4 T-14 `keyring_log_fork`: C holds a forked log; an admin entry anchored at the real
/// head arrives (C-8.2 anchor check).
#[test]
fn keyring_log_fork() {
    run_local(async {
        let mut fx = fixture().await;
        let (k1, k2) = concurrent_writes(&fx).await;
        ForkView::install(&fx.c.net, fx.sid, k1, vec![Edit::Swap(k1, k2)]);
        fx.c.flush().await;
        assert_eq!(fx.c.sync.debug_state(fx.sid).await.unwrap().seq, k2);
        fx.s.share(
            "/",
            crate::sharing::opts(
                "dave@example.org",
                Role::Reader,
                true,
                fsync_client::Delivery::SelfDelivered,
            ),
        )
        .await
        .unwrap();
        assert_tamper(&mut fx, &[TamperCheck::KeyringFork]).await;
    });
}

/// C-20.4 T-15 `faulty_writer_edges`: spec 5.3 (an authentic writer registered an edge
/// list that differs from its manifest): `FaultyWriter`, the space is not faulted.
#[test]
fn faulty_writer_edges() {
    run_local(async {
        let fx = fixture().await;
        let bs = fx.b.sync.space_by_id(fx.sid).await.unwrap();
        // Genuine chunk IDs of another object, so the server accepts the edge list.
        let uploads = crate::util::capture(&fx.b.net, Matcher::call(calls::CHUNKS_PUT));
        let edges_calls = crate::util::capture(&fx.b.net, Matcher::call(calls::EDGES));
        put(&bs, "/other.bin", &data("other", 300_000)).await;
        fx.b.flush().await;
        let manifest = fsync_e2e::calls::url_path(&edges_calls.borrow()[0].url)
            .split('/')
            .nth(5)
            .unwrap()
            .to_string();
        let other: Vec<ChunkId> = uploads
            .borrow()
            .iter()
            .flat_map(|r| {
                from_seq::<fsync_proto::api::ChunkUpload>(&r.body)
                    .map(|x| x.expect("upload item").chunk_id)
                    .collect::<Vec<_>>()
            })
            .filter(|c| c.to_hex() != manifest)
            .collect();
        assert!(!other.is_empty());
        bs.debug_put_with_edges("/faulty.bin", data("faulty", 300_000), vec![other[0]])
            .await
            .expect("put with wrong edges");
        fx.b.flush().await;
        assert!(
            bs.pending().await.unwrap().is_empty(),
            "the server accepted it"
        );
        let mut c = fx.c;
        c.flush().await;
        let cs = c.sync.space_by_id(fx.sid).await.unwrap();
        let n = cs.node("/faulty.bin").await.unwrap().expect("listed");
        assert!(matches!(n.read_all().await, Err(Error::FaultyWriter(_))));
        c.wait_event(|e| matches!(e, Event::FaultyWriter { .. }))
            .await;
        assert!(matches!(cs.status(), SpaceStatus::Ok), "not server tamper");
        assert_eq!(
            read(&cs, "/base.txt").await.as_deref(),
            Some(&b"verified before"[..])
        );
    });
}

/// C-20.4 T-16 `non_canonical_encoding`: encoding.md E-2 (a non-minimal integer).
#[test]
fn non_canonical_encoding() {
    run_local(async {
        let mut fx = fixture().await;
        let seqs = fx.a_writes("t16", 1).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::Rewrite(
                seqs[0],
                Box::new(|b| non_minimal_uint(b, "device_seq")),
            )],
        );
        assert_tamper(&mut fx, &[TamperCheck::NonCanonical]).await;
    });
}

/// C-20.4 T-17 `chunk_tamper`: spec 5.2 (chunk IDs and tags verified); the cache is not
/// polluted and the space is not faulted.
#[test]
fn chunk_tamper() {
    run_local(async {
        let fx = fixture().await;
        let bytes = data("chunky", 400_000);
        put(&fx.s, "/chunky.bin", &bytes).await;
        fx.a.flush().await;
        fx.c.flush().await;
        let cs = fx.c.sync.space_by_id(fx.sid).await.unwrap();
        let n = cs.node("/chunky.bin").await.unwrap().unwrap();
        let mut flipped = false;
        let rule =
            fx.c.net
                .on_http(Matcher::call(calls::CHUNKS_READ), move |_, resp| {
                    if flipped || resp.status != 200 {
                        return Action::Keep;
                    }
                    let mut items: Vec<ChunkRead> = from_seq::<ChunkRead>(&resp.body)
                        .map(|x| x.expect("chunk read"))
                        .collect();
                    // Leave the manifest alone; flip a data chunk byte.
                    if items.len() == 1 && items[0].ciphertext.0.len() < 4096 {
                        return Action::Keep;
                    }
                    let last = items.last_mut().unwrap();
                    let l = last.ciphertext.0.len();
                    last.ciphertext.0[l / 2] ^= 1;
                    resp.body = items.iter().flat_map(|i| i.to_cbor()).collect();
                    flipped = true;
                    Action::Keep
                });
        assert!(n.read_all().await.is_err(), "tampered chunk rejected");
        assert!(matches!(cs.status(), SpaceStatus::Ok));
        fx.c.net.remove(rule);
        assert_eq!(
            n.read_all().await.unwrap(),
            bytes,
            "the cache was not polluted"
        );
    });
}

/// C-20.4 T-18 `space_id_mismatch_on_create`: C-18.5 step 5 (the response MUST name the
/// computed space ID).
#[test]
fn space_id_mismatch_on_create() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let mut a = env
            .account(&env.person("alice@example.org"), "A", DeviceOpts::default())
            .await;
        a.net
            .on_http(Matcher::call(calls::SPACE_CREATE), |_, resp| {
                if resp.status == 200 {
                    resp.body = serde_json::to_vec(&serde_json::json!({
                        "space_id": "00112233445566778899aabbccddeeff"
                    }))
                    .unwrap();
                }
                Action::Done
            });
        match a.sync.create_space("forged").await {
            Err(Error::Tamper(r)) => assert_eq!(r.check, TamperCheck::ServerResponse),
            other => panic!("expected Tamper(ServerResponse), got {other:?}"),
        }
        let ev = a.wait_event(|e| matches!(e, Event::Tamper { .. })).await;
        let Event::Tamper { report, .. } = ev else {
            unreachable!()
        };
        assert_eq!(report.check, TamperCheck::ServerResponse);
        // Exactly once (no space exists to be faulted).
        let more = a
            .drain_events()
            .into_iter()
            .filter(|e| matches!(e, Event::Tamper { .. }))
            .count();
        assert_eq!(more, 0, "one Tamper event");
    });
}

/// C-20.4 T-19 `op_epoch_not_current`: spec 6.5 step 3a / 4.4 (new writes MUST use the
/// newest epoch at `keyring_len`).
#[test]
fn op_epoch_not_current() {
    run_local(async {
        let mut fx = fixture().await;
        // An epoch rotation: Dave joins and is removed.
        let dave = fx
            .env
            .account(
                &fx.env.person("dave@example.org"),
                "D",
                DeviceOpts::default(),
            )
            .await;
        fx.env.advance(31 * DAY);
        invite_and_join(&fx.a, &fx.s, "/", &dave, Role::Reader, "/base.txt").await;
        fx.s.remove_member(dave.account())
            .await
            .expect("remove dave");
        fx.a.flush().await;
        fx.b.flush().await;
        let bs = fx.b.sync.space_by_id(fx.sid).await.unwrap();
        let old = bs
            .debug_sign_batch_with_epoch(
                vec![(fsync_tree::ROOT, "old".into(), Some(MetaValue::Int(0)))],
                0,
            )
            .await
            .expect("signed under the previous epoch");
        fx.c.flush().await;
        let seqs = fx.a_writes("t19", 1).await;
        ForkView::install(
            &fx.c.net,
            fx.sid,
            seqs[0],
            vec![Edit::InsertAfter(seqs[0], old)],
        );
        assert_tamper(&mut fx, &[TamperCheck::EpochAtKeyring]).await;
    });
}
