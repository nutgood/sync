//! Promotion with a lease, device revocation, region redirects and stale keyring /
//! device_seq recovery (C-20.3 E-16, E-25, E-26, E-29).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use fsync_client::store::{SecretRecord, akey_name, table};
use fsync_client::{
    AccountStatus, Delivery, Error, Event, KeyChoice, KeyId, LinkRights, LocalStore, Role,
};
use fsync_client_native::FileStore;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::KeySeed;
use fsync_crypto::wrap::{KemWrapAd, kem_unwrap};
use fsync_e2e::{Action, DeviceOpts, Matcher, TestEnv, calls, coverage, eventually, run_local};
use fsync_proto::ErrorCode;
use fsync_proto::chain::{ChainBody, ChainEntry};
use fsync_proto::codec::from_slice;
use fsync_proto::log::Batch;

use crate::sharing::{invite_and_join, opts, wait_read};
use crate::util::{capture, put, read};

const DAY: Duration = Duration::from_secs(86_400);

/// Counts problem responses with `code` on `m`.
fn count_code(net: &fsync_e2e::TamperHandle, m: Matcher, code: &'static str) -> Rc<Cell<usize>> {
    let n = Rc::new(Cell::new(0));
    let n2 = n.clone();
    net.on_http(m, move |_, resp| {
        if resp.status >= 400
            && serde_json::from_slice::<serde_json::Value>(&resp.body)
                .is_ok_and(|v| v["code"] == code)
        {
            n2.set(n2.get() + 1);
        }
        Action::Keep
    });
    n
}

/// C-20.3 E-16 `promotion_with_lease`: spec 7.5 (promotion of a shared subtree into a
/// mounted child space), C-14.2 step 6 (`head_conflict` ×3 → lease), API Leases
/// (`lease_held` for other writers while the lease is held).
#[test]
fn promotion_with_lease() {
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
        let d2 = env
            .second_device(&alice, "A2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s = alice.sync.space("projects").await.unwrap();
        put(&s, "/projects/x/a.txt", b"x/a").await;
        put(&s, "/projects/x/sub/b.txt", b"x/sub/b").await;
        put(&s, "/projects/y.txt", b"y").await;
        alice.flush().await;
        let s2 = d2.sync.space("projects").await.unwrap();
        wait_read(&d2, s.id(), "/projects/y.txt").await;
        let lease_held = count_code(&d2.net, Matcher::append(), "lease_held");
        let conflicts = count_code(
            &alice.net,
            Matcher::call(calls::KEYRING_APPEND),
            "head_conflict",
        );

        // Every promotion attempt is held until D2 has appended to the parent: three
        // `head_conflict`s, then a lease.
        let mut gate = alice.net.hold(Matcher::call(calls::KEYRING_APPEND));
        let sc = s.clone();
        let share = tokio::task::spawn_local(async move {
            sc.share(
                "/projects/x",
                opts(
                    "bob@example.org",
                    Role::Reader,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
        });
        let mut d2_writes = Vec::new();
        for i in 0..3 {
            gate.arrived().await;
            let p = format!("/d2-{i}.txt");
            put(&s2, &p, p.as_bytes()).await;
            d2.flush().await;
            d2_writes.push(p);
            let next = alice.net.hold(Matcher::call(calls::KEYRING_APPEND));
            gate.release();
            gate = next;
        }
        // The fourth attempt carries the lease: D2's append meanwhile gets `lease_held`.
        gate.arrived().await;
        assert_eq!(conflicts.get(), 3, "head_conflict ×3 before the lease");
        assert!(alice.net.count(calls::LEASE) >= 1, "POST .../lease");
        put(&s2, "/d2-lease.txt", b"during the lease").await;
        d2_writes.push("/d2-lease.txt".into());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while lease_held.get() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "D2 never saw lease_held"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        gate.release();
        let inv = share.await.unwrap().expect("promotion and invitation");
        let child = inv.space_id;
        assert_ne!(child, s.id());

        // Bob joins S' only.
        let sid = bob
            .sync
            .accept_invite(&inv.link, None)
            .await
            .expect("accept");
        assert_eq!(sid, child);
        assert_eq!(wait_read(&bob, child, "/a.txt").await, b"x/a");
        assert_eq!(wait_read(&bob, child, "/sub/b.txt").await, b"x/sub/b");
        let listed = bob.sync.spaces().await.unwrap();
        assert!(listed.iter().any(|i| i.space_id == child));
        assert!(
            !listed.iter().any(|i| i.space_id == s.id()),
            "Bob sees only S'"
        );

        // Alice writes under /projects/x: it lands in S'.
        let n = put(&s, "/projects/x/new.txt", b"into the child").await;
        assert_eq!(n.space().id(), child);
        alice.flush().await;
        assert_eq!(wait_read(&bob, child, "/new.txt").await, b"into the child");

        // Every D2 write is present in the parent.
        d2.flush().await;
        alice.flush().await;
        for p in &d2_writes {
            let want: &[u8] = if p == "/d2-lease.txt" {
                b"during the lease"
            } else {
                p.as_bytes()
            };
            let got = eventually(&[&alice, &d2], &format!("{p} present"), || async {
                read(&s, p).await
            })
            .await;
            assert_eq!(got, want, "{p}");
        }
        assert!(lease_held.get() >= 1);
        let _ = alice.drain_events();
        alice.assert_called(coverage::E16);
    });
}

/// The raw seed of `(key_id, generation)` stored by a stopped device (C-5.2 secrets).
async fn stored_akey(dir: &std::path::Path, key_id: &KeyId, generation: u32) -> Option<[u8; 32]> {
    let store = FileStore::open(dir).expect("store");
    let v = store
        .get(table::SECRETS, &akey_name(key_id, generation))
        .await
        .expect("get")?;
    let rec: SecretRecord = from_slice(&v).expect("secret record");
    rec.data.0.as_slice().try_into().ok()
}

/// C-20.3 E-25 `device_revoke_rotation`: spec 4.2 / 13.3 `revoke()` (remove-device, key
/// rotation, `account-key` entries, epoch rotation where admin), spec 7.3 (other admins
/// rotate promptly), C-14.4 step 2 (exactly one `RecoveryWrap` per recoverable key, sorted
/// by `key_id`, opening with the new primary seed).
#[test]
fn device_revoke_rotation() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d1 = env
            .account(
                &env.person("alice@example.org"),
                "D1",
                DeviceOpts::default(),
            )
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "B1", DeviceOpts::default())
            .await;
        env.advance(31 * DAY);
        let d2 = env
            .second_device(&d1, "D2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let d3 = env
            .second_device(&d1, "D3", DeviceOpts::default(), KeyChoice::Own)
            .await;
        let account = d1.account();
        let own = d1.sync.space("mine").await.unwrap();
        put(&own, "/mine.txt", b"own space").await;
        d1.flush().await;
        let d3_space = d3.sync.create_space("d3").await.unwrap();
        put(&d3_space, "/d3.txt", b"own key").await;
        d3.flush().await;
        // Bob's space; Alice is a writer there.
        let bs = bob.sync.space("bobs").await.unwrap();
        put(&bs, "/b.txt", b"bob").await;
        bob.flush().await;
        let bsid = invite_and_join(&bob, &bs, "/", &d1, Role::Writer, "/b.txt").await;

        let devs = d1.sync.devices().list().await.unwrap();
        let primary = devs.iter().find(|d| d.this_device).unwrap().keys[0];
        let d2_id = devs.iter().find(|d| d.label == "D2").unwrap().device_id;
        let d3_key = devs.iter().find(|d| d.label == "D3").unwrap().keys[0];
        let chain = capture(&d1.net, Matcher::call(calls::CHAIN_APPEND));
        let keyring = capture(&d1.net, Matcher::call(calls::KEYRING_APPEND));
        let app_chain = capture(&d3.net, Matcher::call(calls::CHAIN_APPEND));
        let own_before = d1.sync.debug_state(own.id()).await.unwrap().keyring_n;
        let bob_before = bob.sync.debug_state(bsid).await.unwrap().keyring_n;

        let out = d1.sync.devices().revoke(d2_id).await.expect("revoke");
        // D2 could read the recoverable app key via the primary. D1 cannot
        // sign for that key. Only D3 has the direct app grant.
        assert_eq!(out.unrotated, [d3_key]);
        assert!(out.without_holder.is_empty());
        let entries: Vec<ChainEntry> = chain
            .borrow()
            .iter()
            .map(|r| from_slice(&r.body).expect("chain entry"))
            .collect();
        assert!(matches!(entries[0].body, ChainBody::RemoveDevice(_)));
        let rot = entries
            .iter()
            .find_map(|e| match &e.body {
                ChainBody::RotateKey(r) if r.key_id == primary => Some(r.clone()),
                _ => None,
            })
            .expect("primary rotate-key");
        // Exactly one RecoveryWrap: D3's own key (sorted by key_id trivially).
        assert_eq!(rot.rewraps.len(), 1);
        assert_eq!(rot.rewraps[0].key_id, d3_key);
        assert!(rot.grants.iter().all(|g| g.device_id != d2_id));
        // account-key in both spaces; the epoch rotation only where Alice is admin.
        assert!(!keyring.borrow().is_empty());
        d1.flush().await;
        let own_after = d1.sync.debug_state(own.id()).await.unwrap().keyring_n;
        assert!(
            own_after >= own_before + 2,
            "account-key + epoch in the own space"
        );
        assert_eq!(
            read(&own, "/mine.txt").await.as_deref(),
            Some(&b"own space"[..])
        );

        // Bob's admin client rotates the epoch of his space within 60 s.
        eventually(&[&bob], "Bob verifies Alice's account-key", || async {
            let n = bob.sync.debug_state(bsid).await.ok()?.keyring_n;
            (n > bob_before).then_some(())
        })
        .await;
        let after_account_key = bob.sync.debug_state(bsid).await.unwrap().keyring_n;
        env.advance(Duration::from_secs(61));
        let rotated = eventually(&[&bob], "Bob rotates the epoch", || async {
            let n = bob.sync.debug_state(bsid).await.ok()?.keyring_n;
            (n > after_account_key).then_some(n)
        })
        .await;
        assert!(rotated > after_account_key);
        // Alice still reads and writes in Bob's space.
        let abs = d1.sync.space_by_id(bsid).await.unwrap();
        put(&abs, "/after.txt", b"after revocation").await;
        d1.flush().await;
        assert_eq!(
            wait_read(&bob, bsid, "/after.txt").await,
            b"after revocation"
        );

        // D2 is gone.
        eventually(&[&d2], "D2 has no account", || async {
            let _ = d2.sync.me().await;
            matches!(d2.sync.account_status(), AccountStatus::NoAccount).then_some(())
        })
        .await;
        assert!(d2.sync.space_by_id(own.id()).await.is_err());

        // D3 discovers the removal on a normal sync and rotates exactly
        // once without an explicit visit to the device settings.
        d3.flush().await;
        d3.flush().await;
        let rotations: Vec<ChainEntry> = app_chain
            .borrow()
            .iter()
            .map(|r| from_slice(&r.body).expect("app chain entry"))
            .filter(
                |e: &ChainEntry| matches!(&e.body, ChainBody::RotateKey(k) if k.key_id == d3_key),
            )
            .collect();
        assert_eq!(rotations.len(), 1);
        let devs3 = d3.sync.devices().list().await.unwrap();
        assert!(!devs3.iter().any(|d| d.device_id == d2_id));
        put(&d3_space, "/d3-after.txt", b"still works").await;
        d3.flush().await;
        assert!(d3_space.pending().await.unwrap().is_empty());

        // The primary rotation initially rewrapped D3's original generation.
        // The direct holder has since replaced it.
        let d3_gen = rot.rewraps[0].generation;
        drop((own, abs, d3_space));
        let s1 = d1.stop().await;
        let s3 = d3.stop().await;
        let new_primary = stored_akey(s1.dir.path(), &primary, rot.generation)
            .await
            .expect("D1 holds the new primary generation");
        assert!(
            stored_akey(s3.dir.path(), &d3_key, d3_gen + 1)
                .await
                .is_some()
        );
        let d3_seed = stored_akey(s3.dir.path(), &d3_key, d3_gen)
            .await
            .expect("D3 seed");
        let kp = KemKeyPair::from_seed(&KeySeed::from_bytes(new_primary));
        let opened = kem_unwrap(
            &kp,
            &rot.rewraps[0].wrapped.0,
            &KemWrapAd::AccountKeyToPrimary {
                account_id: account.0,
                key_id: d3_key.0,
                generation: d3_gen,
                primary_generation: rot.generation,
            },
        )
        .expect("the RecoveryWrap opens with the new primary seed");
        assert_eq!(*opened, d3_seed);
        let _ = Event::MasterBlobFetched;
        let mut all = s1.net.calls();
        all.extend(bob.calls());
        for c in coverage::E25 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-26 `wrong_region_redirect`: API Errors `421 wrong_region` with `api` (C-7.2:
/// the space's override base URL), C-17.4.
#[test]
fn wrong_region_redirect() {
    run_local(async {
        let env = TestEnv::default_env().await;
        // A compact local write needs no log read. Let a second device move
        // the head and keep background polls from racing the foreground pull.
        let manual = DeviceOpts {
            run: false,
            ..DeviceOpts::http_only()
        };
        let d = env
            .account(&env.person("alice@example.org"), "D1", manual.clone())
            .await;
        let s = d.sync.space("region").await.unwrap();
        d.flush().await;
        let d2 = env
            .second_device(&d, "D2", manual, KeyChoice::Primary)
            .await;
        d2.flush().await;
        let s2 = d2.sync.space_by_id(s.id()).await.unwrap();
        put(&s2, "/remote.txt", b"from D2").await;
        d2.flush().await;

        let port = env.server.url.rsplit(':').next().unwrap();
        let alias = format!("http://localhost:{port}");
        let api = alias.clone();
        let pulls = capture(&d.net, Matcher::call(calls::LOG_GET));
        d.net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                (resp.status, resp.body) = problem_body(
                    ErrorCode::WrongRegion,
                    421,
                    serde_json::json!({ "api": api }),
                );
                resp.headers = vec![("content-type".into(), "application/problem+json".into())];
                Action::Done
            });
        d.flush().await;
        {
            let pulls = pulls.borrow();
            assert_eq!(pulls.len(), 2, "retry the redirected log read once");
            let path = pulls[0].url.strip_prefix(&env.server.url).unwrap();
            assert_eq!(pulls[1].url, format!("{alias}{path}"));
        }
        assert_eq!(
            read(&s, "/remote.txt").await.as_deref(),
            Some(&b"from D2"[..])
        );

        let writes = capture(&d.net, Matcher::append());
        put(&s, "/r.txt", b"after redirect").await;
        d.flush().await;
        assert_eq!(writes.borrow().len(), 1);
        assert!(writes.borrow()[0].url.starts_with(&format!("{alias}/")));
        assert!(s.pending().await.unwrap().is_empty());
        d2.flush().await;
        assert_eq!(
            read(&s2, "/r.txt").await.as_deref(),
            Some(&b"after redirect"[..])
        );
    });
}

/// C-20.3 E-29 `stale_keyring_and_device_seq_recovery`: spec 6.4 step 2 (`stale_keyring` →
/// re-sign against the new keyring), C-9.5 / C-17.4 (`bad_device_seq` after a restored
/// store → adopt the server's value), no tamper finding.
#[test]
fn stale_keyring_and_device_seq_recovery() {
    restore_after(Recovery::Concurrent);
}

#[test]
fn restored_write_survives_interrupted_reconciliation() {
    restore_after(Recovery::LostPull);
}

#[test]
fn restored_write_survives_a_keyring_change_before_resend() {
    restore_after(Recovery::NewKeyring);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Concurrent,
    LostPull,
    NewKeyring,
}

fn restore_after(recovery: Recovery) {
    run_local(async move {
        let env = TestEnv::default_env().await;
        let a1 = env
            .account(
                &env.person("alice@example.org"),
                "A1",
                DeviceOpts::http_only(),
            )
            .await;
        let a2 = env
            .second_device(&a1, "A2", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let s = a1.sync.space("stale").await.unwrap();
        a1.flush().await;
        let sid = s.id();
        let s2 = a2.sync.space("stale").await.unwrap();
        assert_eq!(s2.id(), sid);
        let stale = count_code(&a1.net, Matcher::append(), "stale_keyring");
        let posted = capture(&a1.net, Matcher::append());
        // A1's batch is signed and held; meanwhile A2 appends an invite entry.
        let mut gate = a1.net.hold(Matcher::append());
        put(&s, "/x.txt", b"x").await;
        let a1s = a1.sync.clone();
        let fl = tokio::task::spawn_local(async move { a1s.flush().await });
        gate.arrived().await;
        s2.share(
            "/",
            opts(
                "bob@example.org",
                Role::Reader,
                true,
                Delivery::SelfDelivered,
            ),
        )
        .await
        .expect("invite while A1's batch is in flight");
        gate.release();
        fl.await.unwrap().expect("flush");
        a1.flush().await;
        assert_eq!(stale.get(), 1, "stale_keyring once");
        let bodies: Vec<Batch> = posted
            .borrow()
            .iter()
            .map(|r| from_slice(&crate::util::batch_body(r)).unwrap())
            .collect();
        assert!(bodies.len() >= 2);
        assert_eq!(
            bodies[1].keyring_len,
            bodies[0].keyring_len + 1,
            "re-signed"
        );
        assert_eq!(bodies[1].device_seq, bodies[0].device_seq);
        assert!(s.pending().await.unwrap().is_empty());

        // Restore an older copy of the store: `bad_device_seq`, then the server's value.
        let at_copy = a1.sync.debug_state(sid).await.unwrap();
        drop(s);
        let stopped = a1.stop().await;
        let copy = stopped.snapshot();
        let a1 = stopped.start(&env).await;
        let s = a1.sync.space_by_id(sid).await.unwrap();
        put(&s, "/y1.txt", b"y1").await;
        put(&s, "/y2.txt", b"y2").await;
        a1.flush().await;
        let ds = a1.sync.debug_state(sid).await.unwrap().device_seq;
        drop(s);
        let stopped = a1.stop().await;
        let net = stopped.net.clone();
        let restored = env
            .open_device(
                &stopped.person,
                "A1-restored",
                DeviceOpts {
                    run: recovery == Recovery::Concurrent,
                    ..DeviceOpts::http_only()
                },
                copy,
                net,
            )
            .await;
        // Until the server refuses its stale device_seq, the restored device is served a
        // consistent but lagging view (the position of the copy), so it signs before it can
        // learn its newer batches from the log.
        let lag = Rc::new(Cell::new(true));
        let bad = Rc::new(Cell::new(0usize));
        let (l1, b1) = (lag.clone(), bad.clone());
        let refusal = if recovery == Recovery::NewKeyring {
            "stale_keyring"
        } else {
            "bad_device_seq"
        };
        restored.net.on_http(Matcher::append(), move |_, resp| {
            if resp.status == 409
                && serde_json::from_slice::<serde_json::Value>(&resp.body)
                    .is_ok_and(|v| v["code"] == refusal)
            {
                b1.set(b1.get() + 1);
                l1.set(false);
            }
            Action::Keep
        });
        let (l2, seq_c, head_c) = (lag.clone(), at_copy.seq, at_copy.head);
        restored
            .net
            .on_http(Matcher::call(calls::SPACE_GET), move |_, resp| {
                if l2.get()
                    && let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body)
                {
                    v["seq"] = serde_json::json!(seq_c);
                    v["head"] = serde_json::json!(head_c.to_hex());
                    resp.body = serde_json::to_vec(&v).unwrap();
                }
                Action::Keep
            });
        let l3 = lag.clone();
        let dropped = Rc::new(Cell::new(false));
        let did_drop = dropped.clone();
        restored
            .net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                if l3.get() {
                    fsync_e2e::net::mutate_log_records_raw(resp, |recs| {
                        recs.retain(|r| r.seq <= seq_c)
                    });
                } else if recovery == Recovery::LostPull && !did_drop.replace(true) {
                    return Action::Drop;
                }
                Action::Keep
            });
        let s = restored.sync.space_by_id(sid).await.unwrap();
        put(&s, "/z.txt", b"after restore").await;
        let result = if recovery == Recovery::NewKeyring {
            let mut gate = restored.net.hold(Matcher::append());
            let sync = restored.sync.clone();
            let pending = tokio::task::spawn_local(async move { sync.flush().await });
            gate.arrived().await;
            s2.share(
                "/",
                opts(
                    "later@example.org",
                    Role::Reader,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .expect("keyring advances before this device learns of its earlier writes");
            gate.release();
            pending.await.unwrap()
        } else {
            restored.try_flush().await
        };
        if let Err(e) = result {
            panic!(
                "restored flush failed {e:?}, bad seq replies {}, space {:?}",
                bad.get(),
                s.status()
            );
        }
        assert!(bad.get() >= 1, "{refusal}");
        assert_eq!(dropped.get(), recovery == Recovery::LostPull);
        assert!(s.pending().await.unwrap().is_empty(), "committed");
        assert!(restored.sync.debug_state(sid).await.unwrap().device_seq > ds);
        let mut restored = restored;
        assert!(
            !restored
                .drain_events()
                .iter()
                .any(|e| matches!(e, Event::Tamper { .. })),
            "no tamper finding"
        );
        assert_eq!(read(&s, "/y2.txt").await.as_deref(), Some(&b"y2"[..]));
        assert_eq!(
            read(&s, "/z.txt").await.as_deref(),
            Some(&b"after restore"[..])
        );
        assert_eq!(wait_read(&a2, sid, "/z.txt").await, b"after restore");
    });
}

/// A problem response body with `code`, `status` and the `extra` members.
fn problem_body(code: ErrorCode, status: u16, extra: serde_json::Value) -> (u16, Vec<u8>) {
    let p = fsync_proto::Problem::new(code, "test");
    let mut v = serde_json::to_value(&p).unwrap();
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    v["status"] = serde_json::json!(status);
    (status, serde_json::to_vec(&v).unwrap())
}

/// Regression (Implementation note e2e-8): a server that commits a batch and still answers
/// `bad_device_seq` with `seq >= device_seq` must not make the client re-sign and commit
/// the same intent twice; the log's bytes decide that it committed.
#[test]
fn committed_batch_reported_bad_device_seq() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("alice@example.org"),
                "D1",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("lying").await.unwrap();
        put(&s, "/a.txt", b"a").await;
        d.flush().await;
        let sid = s.id();
        let before = d.sync.debug_state(sid).await.unwrap();
        let mut lied = false;
        d.net.on_http(Matcher::append(), move |req, resp| {
            if !lied && resp.status == 200 {
                lied = true;
                let b: Batch = from_slice(&crate::util::batch_body(req)).unwrap();
                let (st, body) = problem_body(
                    ErrorCode::BadDeviceSeq,
                    409,
                    serde_json::json!({ "seq": b.device_seq }),
                );
                resp.status = st;
                resp.headers = vec![("content-type".into(), "application/problem+json".into())];
                resp.body = body;
            }
            Action::Keep
        });
        let posted = capture(&d.net, Matcher::append());
        put(&s, "/b.txt", b"b").await;
        d.flush().await;
        d.flush().await;
        assert!(s.pending().await.unwrap().is_empty(), "committed");
        let after = d.sync.debug_state(sid).await.unwrap();
        assert_eq!(after.seq, before.seq + 1, "one batch, not a duplicate");
        assert_eq!(after.device_seq, before.device_seq + 1);
        assert_eq!(posted.borrow().len(), 1, "never re-signed and resent");
        let mut d = d;
        assert!(
            !d.drain_events()
                .iter()
                .any(|e| matches!(e, Event::Tamper { .. }))
        );
        assert_eq!(read(&s, "/b.txt").await.as_deref(), Some(&b"b"[..]));
    });
}

/// Regression: a server alternating `wrong_region` between two bases does not keep the
/// client looping (at most one redirect per catch-up or flush), and a non-https override
/// (without `allow_http`'s `http://`) is never stored.
#[test]
fn wrong_region_bounded() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("alice@example.org"),
                "D1",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        let s = d.sync.space("ping-pong").await.unwrap();
        d.flush().await;
        let sid = s.id();
        let port = env.server.url.rsplit(':').next().unwrap().to_string();
        let bases = [
            format!("http://localhost:{port}"),
            format!("http://127.0.0.1:{port}"),
        ];
        let redirects = Rc::new(Cell::new(0usize));
        let r2 = redirects.clone();
        let rule = d
            .net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                let i = r2.get();
                r2.set(i + 1);
                let (st, body) = problem_body(
                    ErrorCode::WrongRegion,
                    421,
                    serde_json::json!({ "api": bases[i % 2] }),
                );
                resp.status = st;
                resp.headers = vec![("content-type".into(), "application/problem+json".into())];
                resp.body = body;
                Action::Keep
            });
        // Another device writes so that D1 has something to fetch.
        let d2 = env
            .second_device(&d, "D2", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let s2 = d2.sync.space_by_id(sid).await.unwrap();
        d2.flush().await;
        put(&s2, "/x.txt", b"x").await;
        d2.flush().await;
        let r = tokio::time::timeout(Duration::from_secs(30), d.sync.flush()).await;
        assert!(r.is_ok(), "flush returns instead of looping");
        let n = redirects.get();
        assert!(
            (1..=4).contains(&n),
            "at most one redirect followed per catch-up: {n}"
        );
        d.net.remove(rule);

        // A non-http(s) override is refused and not stored.
        let urls: Rc<RefCell<Vec<String>>> = Default::default();
        let u2 = urls.clone();
        d.net.on_request(Matcher::call(calls::LOG_GET), move |req| {
            u2.borrow_mut().push(req.url.clone());
            None
        });
        let mut once = true;
        d.net
            .on_http(Matcher::call(calls::LOG_GET), move |_, resp| {
                if once {
                    once = false;
                    let (st, body) = problem_body(
                        ErrorCode::WrongRegion,
                        421,
                        serde_json::json!({ "api": "ftp://evil.example" }),
                    );
                    resp.status = st;
                    resp.headers = vec![("content-type".into(), "application/problem+json".into())];
                    resp.body = body;
                }
                Action::Keep
            });
        let _ = d.sync.flush().await;
        d.flush().await;
        assert!(
            !urls.borrow().iter().any(|u| u.starts_with("ftp:")),
            "{:?}",
            urls.borrow()
        );
        assert_eq!(read(&s, "/x.txt").await.as_deref(), Some(&b"x"[..]));
    });
}

/// server.md note server-spaces-3: a member whose account was reset cannot sign in, but
/// their record stays until an admin removes it. Sharing goes on in the meantime.
#[test]
fn a_reset_member_does_not_block_sharing() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let person = async |name: &str| {
            let who = env.person(&format!("{name}@example.org"));
            env.account(&who, name, DeviceOpts::default()).await
        };
        let alice = person("alice").await;
        let bob = person("bob").await;
        let carol = person("carol").await;
        env.advance(31 * DAY);
        let s = alice.sync.space("team").await.unwrap();
        put(&s, "/one/x.txt", b"1").await;
        put(&s, "/two/x.txt", b"2").await;
        alice.flush().await;
        invite_and_join(&alice, &s, "/one", &bob, Role::Reader, "/x.txt").await;
        invite_and_join(&alice, &s, "/", &bob, Role::Reader, "/two/x.txt").await;
        let gone = bob.account();
        bob.sync.recovery().start_reset().await.unwrap();
        env.advance(8 * DAY);
        env.server.run_maintenance_once().await;
        alice.flush().await;

        // A new folder copies the stale record. An existing one holds it directly, and
        // adding someone without history there wraps a new key for every member.
        invite_and_join(&alice, &s, "/two", &carol, Role::Writer, "/x.txt").await;
        let inv = s
            .share(
                "/one",
                opts(
                    "carol@example.org",
                    Role::Reader,
                    false,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        let one = carol.sync.accept_invite(&inv.link, None).await.unwrap();
        assert_eq!(wait_read(&carol, one, "/x.txt").await, b"1");

        s.remove_member(gone).await.unwrap();
        for space in alice.sync.spaces().await.unwrap() {
            let held = alice.sync.space_by_id(space.space_id).await.unwrap();
            let members = held.members().await.unwrap();
            let stale = members.iter().filter(|m| m.member.0 == gone.0).count();
            assert_eq!(stale, usize::from(space.space_id == one));
        }
    });
}

/// S-9.3.2 with real servers and clients: Bob is a writer of C, then also a member of R
/// above it. D beneath C follows C while R's grant is raised and removed.
#[test]
fn overlapping_grants_keep_the_narrower_access() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let person = async |name: &str| {
            let who = env.person(&format!("{name}@example.org"));
            env.account(&who, name, DeviceOpts::default()).await
        };
        let alice = person("alice").await;
        let bob = person("bob").await;
        env.advance(31 * DAY);
        let r = alice.sync.space("team").await.unwrap();
        put(&r, "/c/d/x.txt", b"1").await;
        put(&r, "/c/y.txt", b"1").await;
        put(&r, "/z.txt", b"1").await;
        alice.flush().await;
        let c = invite_and_join(&alice, &r, "/c", &bob, Role::Writer, "/y.txt").await;
        let c = alice.sync.space_by_id(c).await.unwrap();
        let share = opts(
            "carol@example.org",
            Role::Reader,
            true,
            Delivery::SelfDelivered,
        );
        let d = c.share("/d", share).await.unwrap().space_id;
        let d = alice.sync.space_by_id(d).await.unwrap();
        invite_and_join(&alice, &r, "/", &bob, Role::Reader, "/z.txt").await;
        let who = bob.account();
        let role = async |s: &fsync_client::Space| {
            let members = s.members().await.unwrap();
            let m = members.into_iter().find(|m| m.member.0 == who.0);
            m.map(|m| (m.role, m.inherited))
        };
        let narrow = (Some((Role::Writer, false)), Some((Role::Writer, true)));
        assert_eq!((role(&c).await, role(&d).await), narrow);
        // An admin of R would have to sign in C and D too.
        let refused = r.set_role(who, Role::Admin).await;
        assert!(
            matches!(&refused, Err(Error::InvalidArgument(m)) if m.contains(&c.id().to_hex())),
            "{refused:?}"
        );
        r.set_role(who, Role::Writer).await.unwrap();
        assert_eq!(role(&r).await, Some((Role::Writer, false)));
        assert_eq!((role(&c).await, role(&d).await), narrow);
        r.remove_member(who).await.unwrap();
        assert_eq!(role(&r).await, None);
        assert_eq!((role(&c).await, role(&d).await), narrow);

        // Content written after the rotation, so with the new keys.
        put(&d, "/new.txt", b"2").await;
        alice.flush().await;
        assert_eq!(wait_read(&bob, d.id(), "/new.txt").await, b"2");
        let own = bob.sync.space_by_id(d.id()).await.unwrap();
        put(&own, "/bob.txt", b"3").await;
        bob.flush().await;
        assert_eq!(wait_read(&alice, d.id(), "/bob.txt").await, b"3");
    });
}

/// Spec 7.5 "A member of S' alone can rotate S'", with S-9.3's parent key check: Bob was
/// removed from R and still administers C, mounted in R, with D beneath it.
#[test]
fn a_former_parent_member_administers_the_child() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let person = async |name: &str| {
            let who = env.person(&format!("{name}@example.org"));
            env.account(&who, name, DeviceOpts::default()).await
        };
        let alice = person("alice").await;
        let bob = person("bob").await;
        let carol = person("carol").await;
        env.advance(31 * DAY);
        let b2 = env
            .second_device(&bob, "bob2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let r = alice.sync.space("team").await.unwrap();
        put(&r, "/c/d/x.txt", b"1").await;
        put(&r, "/c/y.txt", b"1").await;
        put(&r, "/z.txt", b"1").await;
        alice.flush().await;
        invite_and_join(&alice, &r, "/", &bob, Role::Reader, "/z.txt").await;
        let c = invite_and_join(&alice, &r, "/c", &carol, Role::Reader, "/y.txt").await;
        let c = alice.sync.space_by_id(c).await.unwrap();
        let share = opts(
            "dave@example.org",
            Role::Reader,
            true,
            Delivery::SelfDelivered,
        );
        let d = c.share("/d", share).await.unwrap().space_id;
        // Bob reads R, then keeps only a direct grant in C.
        wait_read(&bob, d, "/x.txt").await;
        r.remove_member(bob.account()).await.unwrap();
        invite_and_join(&alice, &r, "/c", &bob, Role::Admin, "/y.txt").await;
        // R's mount key moves on once more, past everything Bob knows of R.
        let root = r.node("/").await.unwrap().unwrap();
        let link = root.share_link(LinkRights::Read).await.unwrap();
        assert_eq!(link.space_id, r.id());
        r.remove_link(link.member).await.unwrap();
        bob.flush().await;

        let own = bob.sync.space_by_id(c.id()).await.unwrap();
        let n = async || bob.sync.debug_state(c.id()).await.unwrap().keyring_n;
        let before = n().await;
        own.remove_member(carol.account()).await.unwrap();
        assert_eq!(n().await, before + 2, "removal and epoch");
        let AccountStatus::Ready { device_id, .. } = b2.sync.account_status() else {
            panic!("not ready");
        };
        let out = bob.sync.devices().revoke(device_id).await.unwrap();
        assert!(out.incomplete_spaces.is_empty(), "{out:?}");
        assert_eq!(n().await, before + 4, "account key and epoch");
        put(&own, "/new.txt", b"2").await;
        bob.flush().await;
        assert_eq!(wait_read(&alice, c.id(), "/new.txt").await, b"2");
        assert_eq!(wait_read(&alice, d, "/x.txt").await, b"1");
        carol.flush().await;
        let gone = carol.sync.space_by_id(c.id()).await.unwrap();
        assert_eq!(read(&gone, "/new.txt").await, None);
    });
}

/// A mounted space can be deleted while its parent stays active. The original
/// owner and a device that missed the deletion must both be able to change
/// membership, including the remaining sibling.
#[test]
fn deleting_a_mounted_space_keeps_its_parent_manageable() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env
            .account(&env.person("alice@example.org"), "A", DeviceOpts::default())
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "B", DeviceOpts::default())
            .await;
        env.advance(31 * DAY);
        let root = alice.sync.space("team").await.unwrap();
        put(&root, "/discard/sub/a", b"a").await;
        put(&root, "/keep/b", b"b").await;
        put(&root, "/c", b"c").await;
        alice.flush().await;
        invite_and_join(&alice, &root, "/", &bob, Role::Reader, "/c").await;
        let mount = async |parent: &fsync_client::Space, path: &str| {
            let invite = opts(
                "carol@example.org",
                Role::Reader,
                true,
                Delivery::SelfDelivered,
            );
            parent.share(path, invite).await.unwrap().space_id
        };
        let discard = mount(&root, "/discard").await;
        let deleted = alice.sync.space_by_id(discard).await.unwrap();
        let sub = mount(&deleted, "/sub").await;
        let keep = mount(&root, "/keep").await;
        let other = env
            .second_device(&alice, "A2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        wait_read(&other, sub, "/a").await;
        wait_read(&other, keep, "/b").await;
        let stopped = other.stop().await;
        deleted.delete().await.unwrap();
        let followed = alice.sync.followed_spaces().unwrap();
        assert!(
            followed
                .iter()
                .all(|s| ![discard, sub].contains(&s.space_id))
        );
        assert!(followed.iter().any(|s| s.space_id == keep));
        root.set_role(bob.account(), Role::Writer)
            .await
            .expect("owner changes role");
        let other = stopped
            .start_with(
                &env,
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let remote = other.sync.space_by_id(root.id()).await.unwrap();
        // A single missing response for the live sibling cannot drop that mount
        // from the request. The new membership must reach it on the next try.
        let before = other.net.count(calls::KEYRING_APPEND);
        let mut first = true;
        other
            .net
            .on_http(Matcher::call(calls::SPACE_GET), move |req, resp| {
                if first && req.url.ends_with(&keep.to_hex()) {
                    first = false;
                    resp.status = 404;
                    resp.headers = vec![("content-type".into(), "application/problem+json".into())];
                    resp.body = serde_json::to_vec(&fsync_proto::Problem::new(
                        ErrorCode::NotFound,
                        "missing",
                    ))
                    .unwrap();
                }
                Action::Keep
            });
        let missing = remote.remove_member(bob.account()).await.unwrap_err();
        assert_eq!(missing.code(), Some(&ErrorCode::NotFound));
        assert_eq!(other.net.count(calls::KEYRING_APPEND), before);
        remote
            .remove_member(bob.account())
            .await
            .expect("second device revokes access");
        for id in [root.id(), keep] {
            let space = other.sync.space_by_id(id).await.unwrap();
            let members = space.members().await.unwrap();
            assert!(!members.iter().any(|m| m.member.0 == bob.account().0));
        }
    });
}
