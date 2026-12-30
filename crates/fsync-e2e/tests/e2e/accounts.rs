//! Accounts, sessions, devices, recovery and reset (C-20.3 E-01 .. E-07).

use fsync_client::{AccountStatus, EnrollmentOutcome, Error, Event, KeyChoice, SignUpOutcome};
use fsync_e2e::calls;
use fsync_e2e::coverage;
use fsync_e2e::env::ceremony_answers;
use fsync_e2e::{DeviceOpts, Matcher, TestEnv, eventually, run_local};
use fsync_proto::chain::{ChainBody, ChainEntry, Signer};
use fsync_proto::codec::from_slice;
use fsync_proto::json::b64_decode;

use crate::util::capture;

/// C-20.3 E-01 `signup_first_device`: spec 4.6 (master key ceremony), 14.2 (account
/// creation), C-6.8 (no space operation before the ceremony), API Accounts.
#[test]
fn signup_first_device() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env.device(&alice, "d1", DeviceOpts::default()).await;
        assert_eq!(d.sync.account_status(), AccountStatus::NoAccount);
        let create = capture(&d.net, Matcher::call(calls::ACCOUNT_CREATE));

        let account_id = match d.sync.sign_up().await {
            Ok(SignUpOutcome::Created { account_id }) => account_id,
            other => panic!("sign_up: {other:?}"),
        };
        assert_eq!(
            d.sync.account_status(),
            AccountStatus::MasterKeyUnconfirmed { account_id }
        );

        // spec 4.6: FSMK1 text of 15 groups, a 37-byte QR payload, two distinct groups.
        let c = d.sync.master_key_ceremony().expect("ceremony pending");
        assert!(c.text.starts_with("FSMK1-"));
        assert_eq!(c.text.split('-').count(), 16);
        assert_eq!(c.qr_payload.len(), 37);
        assert_ne!(c.ask_groups[0], c.ask_groups[1]);
        assert!(c.ask_groups.iter().all(|g| (1..=15).contains(g)));

        // C-6.8: space operations are refused until the ceremony is confirmed.
        assert!(matches!(
            d.sync.space("music").await,
            Err(Error::MasterKeyNotConfirmed)
        ));

        // A wrong group fails; the right one passes.
        let mut wrong = ceremony_answers(&c);
        let first = wrong[0].1.clone();
        let flipped: String = first
            .chars()
            .enumerate()
            .map(|(i, ch)| {
                if i == 0 {
                    if ch == 'Z' { 'Y' } else { 'Z' }
                } else {
                    ch
                }
            })
            .collect();
        wrong[0].1 = flipped;
        assert!(d.sync.confirm_master_key(&wrong).await.is_err());
        assert!(matches!(
            d.sync.account_status(),
            AccountStatus::MasterKeyUnconfirmed { .. }
        ));
        let c2 = d.sync.master_key_ceremony().expect("still pending");
        assert_eq!(
            c2.text, c.text,
            "the master key does not change on a failed attempt"
        );
        d.sync
            .confirm_master_key(&ceremony_answers(&c2))
            .await
            .expect("right groups confirm");
        assert!(matches!(
            d.sync.account_status(),
            AccountStatus::Ready { account_id: a, .. } if a == account_id
        ));
        assert!(
            d.sync.master_key_ceremony().is_none(),
            "C-6.8: the local copy is wiped"
        );

        // spec 4.2: account_id = H(entry 0).
        let reqs: Vec<_> = create.borrow().iter().map(|r| r.body.clone()).collect();
        assert_eq!(reqs.len(), 1, "one POST /v1/accounts");
        let body: serde_json::Value = serde_json::from_slice(&reqs[0]).unwrap();
        let entry0 = b64_decode(body["entry"].as_str().unwrap()).unwrap();
        assert_eq!(fsync_proto::ids::account_id_of_bytes(&entry0), account_id);

        let me = d.sync.me().await.expect("GET /v1/me");
        assert_eq!(me.account_id, account_id);
        assert_eq!(me.email, alice.email);
        assert!(me.reset.is_none());

        d.assert_called(coverage::E01);
    });
}

/// C-20.3 E-02 `session_lifecycle`: spec 14.2, API Sessions; C-7.1 (sign-out, new session),
/// C-7.3 (refresh before expiry), C-7.2 (skew correction from the `Date` header).
#[test]
fn session_lifecycle() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let d = env.account(&alice, "d1", DeviceOpts::http_only()).await;
        d.sync.me().await.expect("me");
        let unauthorized = count_status(&d.net, 401);

        // DELETE /v1/sessions/current; the next call opens a new session.
        let before = d.net.count(calls::SESSION_CREATE);
        d.sync.sign_out().await.expect("sign_out");
        assert_eq!(d.net.count(calls::SESSION_DELETE), 1);
        d.sync.me().await.expect("me after sign-out");
        assert_eq!(d.net.count(calls::SESSION_CREATE), before + 1);
        assert_eq!(d.net.count(calls::SESSION_PROVE), before + 1);

        // C-7.3: an hour-long session is refreshed before it expires, so no request is
        // refused with `unauthorized`.
        let n401 = unauthorized.get();
        let before = d.net.count(calls::SESSION_CREATE);
        env.advance(std::time::Duration::from_secs(61 * 60));
        d.sync.me().await.expect("me after 61 min");
        assert_eq!(d.net.count(calls::SESSION_CREATE), before + 1, "refreshed");
        assert_eq!(unauthorized.get(), n401, "refreshed before expiry, no 401");

        // C-7.2: a client clock 5 minutes fast still makes valid request MACs (server.md
        // S-7.3: 60 s window) because the client corrects with the `Date` header.
        let bob = env.person("bob@example.org");
        let mut opts = DeviceOpts::http_only();
        opts.skew_ms = 5 * 60_000;
        let b = env.account(&bob, "skewed", opts).await;
        assert!(b.clock.now_ms() - env.clock(0).now_ms() >= 299_000);
        let me = b.sync.me().await.expect("skewed me");
        assert_eq!(me.email, bob.email);
        let s = b.sync.space("notes").await.expect("skewed space");
        crate::util::put(&s, "/x", b"skew").await;
        b.flush().await;
        assert_eq!(
            crate::util::read(&s, "/x").await.as_deref(),
            Some(&b"skew"[..])
        );

        d.assert_called(coverage::E02);
    });
}

/// Counts responses with `status` on `net` (any call).
pub(crate) fn count_status(
    net: &fsync_e2e::TamperHandle,
    status: u16,
) -> std::rc::Rc<std::cell::Cell<usize>> {
    let n = std::rc::Rc::new(std::cell::Cell::new(0));
    for c in calls::ALL {
        if c == calls::REALTIME {
            continue;
        }
        let n2 = n.clone();
        net.on_http(Matcher::call(c), move |_, resp| {
            if resp.status == status {
                n2.set(n2.get() + 1);
            }
            fsync_e2e::Action::Keep
        });
    }
    n
}

/// Writes `/hello.txt` in `name` and waits until it is committed.
async fn write_hello(d: &fsync_e2e::TestDevice, name: &str, bytes: &[u8]) -> fsync_client::Space {
    let s = d.sync.space(name).await.expect("space");
    crate::util::put(&s, "/hello.txt", bytes).await;
    d.flush().await;
    assert!(s.pending().await.unwrap().is_empty(), "committed");
    s
}

/// C-20.3 E-03 `second_device_primary`: spec 4.2 (enrollment, pairing code and
/// fingerprint, preselection), 13.3 `pair()`, C-18.2.
#[test]
fn second_device_primary() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let e = env.account(&alice, "E", DeviceOpts::default()).await;
        let s = write_hello(&e, "notes", b"from E").await;

        let n = env.device(&alice, "N", DeviceOpts::default()).await;
        let pending = n
            .sync
            .request_enrollment(KeyChoice::Primary)
            .await
            .expect("request_enrollment");
        assert!(matches!(
            n.sync.account_status(),
            AccountStatus::PendingEnrollment { .. }
        ));
        let reqs = e.sync.devices().pending().await.expect("pending");
        let r = reqs
            .iter()
            .find(|r| r.enrollment_id == pending.enrollment_id)
            .expect("E sees the request");
        // spec 4.2: the same code, and an identical fingerprint computed on both sides.
        assert_eq!(r.code, pending.code);
        assert_eq!(r.fingerprint, pending.fingerprint);
        assert_eq!(r.requested_key, KeyChoice::Primary);
        // spec 4.2 preselection: the namespace is not trusted, so `Own` is preselected.
        assert_eq!(r.preselect, KeyChoice::Own);

        let (outcome, approved) = tokio::join!(n.sync.await_enrollment(), async {
            e.sync
                .devices()
                .approve(&pending.enrollment_id, KeyChoice::Primary)
                .await
        });
        approved.expect("approve");
        assert_eq!(
            outcome.expect("await_enrollment"),
            EnrollmentOutcome::Approved {
                key: KeyChoice::Primary
            }
        );
        assert_eq!(n.account(), e.account());
        let devs = e.sync.devices().list().await.expect("devices");
        assert_eq!(devs.len(), 2);

        // N holds the primary key, so it opens E's space and reads the file.
        let ns = n.sync.space("notes").await.expect("N space");
        assert_eq!(ns.id(), s.id());
        let got = eventually(&[&n], "N reads E's file", || async {
            crate::util::read(&ns, "/hello.txt").await
        })
        .await;
        assert_eq!(got, b"from E");

        let mut all = e.calls();
        all.extend(n.calls());
        for c in coverage::E03 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-04 `second_device_own_and_decline`: spec 4.2 (own keys), C-18.2 step 9
/// (`add-key`), decline (`DELETE /v1/enrollments/{id}`).
#[test]
fn second_device_own_and_decline() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let e = env.account(&alice, "E", DeviceOpts::default()).await;
        let primary_space = write_hello(&e, "notes", b"primary").await;

        // N2: approved with its own key.
        let n2 = env.device(&alice, "N2", DeviceOpts::default()).await;
        let p2 = n2
            .sync
            .request_enrollment(KeyChoice::Own)
            .await
            .expect("request");
        let (out, ok) = tokio::join!(n2.sync.await_enrollment(), async {
            e.sync
                .devices()
                .approve(&p2.enrollment_id, KeyChoice::Own)
                .await
        });
        ok.expect("approve own");
        assert_eq!(
            out.expect("await"),
            EnrollmentOutcome::Approved {
                key: KeyChoice::Own
            }
        );
        // C-18.2 step 9: N2 added a key of its own.
        let devs = e.sync.devices().list().await.expect("list");
        let d2 = devs.iter().find(|d| d.label == "N2").expect("N2 listed");
        assert_eq!(d2.keys.len(), 1, "N2 holds exactly its own key");
        let d1 = devs.iter().find(|d| d.this_device).expect("E listed");
        assert!(!d1.keys.contains(&d2.keys[0]));

        // spaces() on N2 excludes spaces wrapped to the primary key.
        let listed = n2.sync.spaces().await.expect("spaces");
        assert!(listed.iter().all(|i| i.space_id != primary_space.id()));
        // N2's own space works.
        let own = n2.sync.create_space("own").await.expect("own space");
        crate::util::put(&own, "/mine.txt", b"own key").await;
        n2.flush().await;
        assert_eq!(
            crate::util::read(&own, "/mine.txt").await.as_deref(),
            Some(&b"own key"[..])
        );

        // N3: declined.
        let n3 = env.device(&alice, "N3", DeviceOpts::default()).await;
        let p3 = n3
            .sync
            .request_enrollment(KeyChoice::Primary)
            .await
            .expect("request");
        let (out, ok) = tokio::join!(n3.sync.await_enrollment(), async {
            e.sync.devices().decline(&p3.enrollment_id).await
        });
        ok.expect("decline");
        assert_eq!(out.expect("await"), EnrollmentOutcome::Declined);
        assert!(!matches!(
            n3.sync.account_status(),
            AccountStatus::Ready { .. }
        ));

        let mut all = n2.calls();
        all.extend(n3.calls());
        all.extend(e.calls());
        for c in coverage::E04 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-05 `self_enroll_own_key`: C-22 SI-13 (`AccountExists`), C-18.3 (enroll-device
/// and add-key signed by the new device, with the ID token).
#[test]
fn self_enroll_own_key() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let e = env.account(&alice, "E", DeviceOpts::default()).await;

        let n = env.device(&alice, "N", DeviceOpts::default()).await;
        let appended = capture(&n.net, Matcher::call(calls::CHAIN_APPEND));
        let account = match n.sync.sign_up().await {
            Ok(SignUpOutcome::AccountExists { account_id }) => account_id,
            other => panic!("expected AccountExists: {other:?}"),
        };
        assert_eq!(account, Some(e.account()));
        n.sync.self_enroll(e.account()).await.expect("self_enroll");
        let n_dev = match n.sync.account_status() {
            AccountStatus::Ready { device_id, .. } => device_id,
            s => panic!("not ready: {s:?}"),
        };

        // The chain shows enroll-device + add-key, both signed by N.
        let bodies: Vec<ChainEntry> = appended
            .borrow()
            .iter()
            .map(|r| from_slice::<ChainEntry>(&r.body).expect("CBOR chain entry"))
            .collect();
        assert_eq!(bodies.len(), 2);
        assert!(matches!(bodies[0].body, ChainBody::EnrollDevice(_)));
        assert!(matches!(bodies[1].body, ChainBody::AddKey(_)));
        assert!(bodies.iter().all(|b| b.signer == Signer::Device(n_dev)));
        // Every chain request of the self-enrollment carried the ID token.
        assert!(
            appended
                .borrow()
                .iter()
                .all(|r| r.header("fsync-id-token").is_some())
        );

        // E sees N; N writes in its own space.
        let devs = e.sync.devices().list().await.expect("list");
        assert!(devs.iter().any(|d| d.device_id == n_dev));
        let s = n.sync.space("mine").await.expect("space");
        crate::util::put(&s, "/n.txt", b"self").await;
        n.flush().await;
        assert_eq!(
            crate::util::read(&s, "/n.txt").await.as_deref(),
            Some(&b"self"[..])
        );

        n.assert_called(coverage::E05);
    });
}

/// Recoverable app keys (4.2, 4.6) are readable from existing primary
/// devices. Only a direct grant lets a device write or rotate that key.
#[test]
fn recoverable_app_key_survives_losing_the_app_and_primary_devices() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("recoverable@example.org");
        let first = env.device(&alice, "primary", DeviceOpts::default()).await;
        first.sync.sign_up().await.unwrap();
        let old = first.sync.master_key_ceremony().unwrap();
        first
            .sync
            .confirm_master_key(&ceremony_answers(&old))
            .await
            .unwrap();
        let private = write_hello(&first, "primary", b"personal").await;

        let app = env.device(&alice, "notes", DeviceOpts::default()).await;
        let pairing = app.sync.request_enrollment(KeyChoice::Own).await.unwrap();
        first
            .sync
            .devices()
            .approve(&pairing.enrollment_id, KeyChoice::Own)
            .await
            .unwrap();
        app.sync.await_enrollment().await.unwrap();
        let notes = write_hello(&app, "notebook", b"before loss").await;
        assert!(
            app.sync
                .spaces()
                .await
                .unwrap()
                .iter()
                .all(|s| s.space_id != private.id())
        );

        // Older clients cannot open app keys held through the primary.
        // Simulate their request against this same real server.
        let legacy_list = first.sync.debug_direct_spaces().await.unwrap();
        assert!(legacy_list.contains(&private.id()));
        assert!(!legacy_list.contains(&notes.id()));
        let listed = first.sync.spaces().await.unwrap();
        let entry = listed
            .iter()
            .find(|s| s.space_id == notes.id())
            .expect("app space visible to primary");
        assert_eq!(entry.role, fsync_client::Role::Reader);
        assert!(!entry.checkpointer);
        let via_primary = first.sync.space_by_id(notes.id()).await.unwrap();
        assert_eq!(
            via_primary.verified_info().unwrap().role,
            fsync_client::Role::Reader
        );
        assert_eq!(
            crate::util::read(&via_primary, "/hello.txt").await.unwrap(),
            b"before loss"
        );
        assert!(via_primary.mkdir("/no-write-grant").await.is_err());

        // Name lookup and home adoption must select writable roots even
        // when an app uses the same namespace and the same name.
        let own = first.sync.space("notebook").await.unwrap();
        assert_ne!(own.id(), notes.id());
        own.mkdir("/my-folder").await.unwrap();
        first.flush().await;
        assert_eq!(first.sync.space("notebook").await.unwrap().id(), own.id());

        let restored = env.device(&alice, "restored", DeviceOpts::default()).await;
        let recovery = restored.sync.recover(&old.text).await.unwrap();
        let new = recovery.complete(&restored.sync, Vec::new()).await.unwrap();
        restored
            .sync
            .confirm_master_key(&ceremony_answers(&new))
            .await
            .unwrap();
        assert_eq!(
            restored.sync.space("notebook").await.unwrap().id(),
            own.id(),
            "a restored primary prefers the original personal drive"
        );
        let restored_notes = restored.sync.space_by_id(notes.id()).await.unwrap();
        assert_eq!(
            crate::util::read(&restored_notes, "/hello.txt")
                .await
                .unwrap(),
            b"before loss"
        );
        crate::util::put(&restored_notes, "/after.txt", b"after loss").await;
        restored.flush().await;
        assert!(restored_notes.pending().await.unwrap().is_empty());

        let again = env.device(&alice, "again", DeviceOpts::default()).await;
        let checkpoint = again.sync.recover(&new.text).await.unwrap();
        assert!(checkpoint.unrecoverable.is_empty());
        again.flush().await;
        let newest = again.sync.space_by_id(notes.id()).await.unwrap();
        assert_eq!(
            newest
                .node("/after.txt")
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("restored file missing, {:?}", newest.status()))
                .read_all()
                .await
                .unwrap(),
            b"after loss"
        );
        assert_eq!(
            newest
                .node("/hello.txt")
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"before loss"
        );
    });
}

/// C-20.3 E-06 `recovery_with_master_key`: spec 4.6 (recovery MUSTs: remove devices,
/// rotate keys, new master key), C-18.4.
#[test]
fn recovery_with_master_key() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let mut d1 = env.device(&alice, "D1", DeviceOpts::default()).await;
        d1.sync.sign_up().await.expect("sign_up");
        let c = d1.sync.master_key_ceremony().expect("ceremony");
        let master = c.text.clone();
        d1.sync
            .confirm_master_key(&ceremony_answers(&c))
            .await
            .expect("confirm");
        let d1_dev = match d1.sync.account_status() {
            AccountStatus::Ready { device_id, .. } => device_id,
            s => panic!("{s:?}"),
        };
        let s1 = write_hello(&d1, "notes", b"before recovery").await;

        let d2 = env.device(&alice, "D2", DeviceOpts::default()).await;
        let rec = d2.sync.recover(&master).await.expect("recover");
        assert_eq!(rec.other_devices.len(), 1);
        assert_eq!(rec.other_devices[0].device_id, d1_dev);
        // The old device learns that the master blob was fetched.
        d1.wait_event(|e| matches!(e, Event::MasterBlobFetched))
            .await;

        let new = rec
            .complete(&d2.sync, vec![d1_dev])
            .await
            .expect("complete");
        let new_master = new.text.clone();
        assert_ne!(new_master, master);
        d2.sync
            .confirm_master_key(&ceremony_answers(&new))
            .await
            .expect("confirm new master");

        // D1 was removed.
        eventually(&[&d1], "D1 loses its account", || async {
            matches!(d1.sync.account_status(), AccountStatus::NoAccount).then_some(())
        })
        .await;

        // D2 reads the old file and writes.
        let s2 = d2.sync.space("notes").await.expect("space");
        assert_eq!(s2.id(), s1.id());
        let got = eventually(&[&d2], "D2 reads the old file", || async {
            crate::util::read(&s2, "/hello.txt").await
        })
        .await;
        assert_eq!(got, b"before recovery");
        crate::util::put(&s2, "/after.txt", b"after recovery").await;
        d2.flush().await;
        assert!(s2.pending().await.unwrap().is_empty());

        // The new master key works on D3; the old one is rejected on D4.
        let d3 = env.device(&alice, "D3", DeviceOpts::default()).await;
        let r3 = d3
            .sync
            .recover(&new_master)
            .await
            .expect("new master recovers");
        assert!(r3.other_devices.iter().any(|d| d.label == "D2"));
        let d4 = env.device(&alice, "D4", DeviceOpts::default()).await;
        assert!(
            d4.sync.recover(&master).await.is_err(),
            "old master rejected"
        );

        let mut all = d2.calls();
        all.extend(d3.calls());
        for c in coverage::E06 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-20.3 E-07 `reset_cancel_and_effect`: spec 14.2 (reset after 7 days, cancel by a
/// primary-key holder), C-18.11.
#[test]
fn reset_cancel_and_effect() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let mut d1 = env.account(&alice, "D1", DeviceOpts::default()).await;
        let old = d1.account();

        let info = d1.sync.recovery().start_reset().await.expect("start_reset");
        d1.wait_event(|e| matches!(e, Event::ResetStarted { .. }))
            .await;
        assert!(d1.sync.me().await.unwrap().reset.is_some());
        d1.sync.recovery().cancel_reset().await.expect("cancel");
        assert!(d1.sync.me().await.unwrap().reset.is_none());

        // Reset again and let it take effect.
        let _ = info;
        d1.sync.recovery().start_reset().await.expect("start again");
        env.advance(std::time::Duration::from_secs(7 * 86_400 + 60));
        env.server.run_maintenance_once().await;

        let d2 = env.device(&alice, "D2", DeviceOpts::default()).await;
        let new = match d2.sync.sign_up().await {
            Ok(SignUpOutcome::Created { account_id }) => account_id,
            other => panic!("sign_up after reset: {other:?}"),
        };
        assert_ne!(new, old);
        fsync_e2e::env::confirm_ceremony(&d2.sync).await;
        assert_eq!(d2.sync.me().await.unwrap().account_id, new);

        eventually(&[&d1], "old device has no account", || async {
            let _ = d1.sync.me().await;
            matches!(d1.sync.account_status(), AccountStatus::NoAccount).then_some(())
        })
        .await;

        let mut all = d1.calls();
        all.extend(d2.calls());
        for c in coverage::E07 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// C-18.11. A reset can be accepted before the live connection is ready.
/// HTTP-only devices never receive the hint, even after they reconnect.
#[test]
fn reset_events_without_realtime() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let mut a = env.account(&alice, "A", DeviceOpts::http_only()).await;
        let mut b = env
            .second_device(&a, "B", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let started = |device: &mut fsync_e2e::TestDevice| {
            device
                .drain_events()
                .into_iter()
                .filter_map(|event| match event {
                    Event::ResetStarted { effective_at_ms } => Some(effective_at_ms),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..2 {
            let info = a.sync.recovery().start_reset().await.unwrap();
            let at = info.effective_at.0 * 1000;
            assert_eq!(started(&mut a), [at]);
            assert_eq!(a.sync.recovery().start_reset().await.unwrap(), info);
            assert_eq!(a.sync.me().await.unwrap().reset, Some(info.clone()));
            assert!(started(&mut a).is_empty());

            assert_eq!(b.sync.me().await.unwrap().reset, Some(info));
            assert_eq!(started(&mut b), [at]);
            a.sync.recovery().cancel_reset().await.unwrap();
            assert!(b.sync.me().await.unwrap().reset.is_none());
            assert!(started(&mut a).is_empty());
            assert!(started(&mut b).is_empty());
        }
    });
}

/// Time spent suspended cannot count towards a reset deadline. Exercise the
/// maintenance index both when the owner intervenes and when no one does.
#[test]
fn reset_after_operator_hold() {
    use fsync_server::domain::accounts::{RESET_DELAY_MS, restore_suspended};
    use fsync_server::store::tables::{self, AccountStatus as Row};
    use fsync_server::{Effect, StoreError};
    use std::time::Duration;

    run_local(async {
        for cancel in [true, false] {
            let env = TestEnv::default_env().await;
            let alice = env.person("alice@example.org");
            let a = env.account(&alice, "A", DeviceOpts::default()).await;
            let account = a.account().0;
            let first = a.sync.recovery().start_reset().await.unwrap();
            a.net.set_offline(true);
            env.advance(Duration::from_secs(86_400));
            let server = env.server.server();
            let state = server.state();
            let held = state.now_ms();
            fsync_server::run_write(state.meta.clone(), move |tx| {
                let mut row = tables::account::T.get(tx, &account)?.unwrap();
                row.status = Row::Suspended;
                fsync_server::auth::session::require_signin(tx, &account, None, held)?;
                tables::account::T.put(tx, &account, &row)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
            env.advance(Duration::from_secs(8 * 86_400));
            env.server.run_maintenance_once().await;

            let now = state.now_ms();
            let effective = now + RESET_DELAY_MS;
            state.write_effects(move |tx| {
                let mut row = tables::account::T.get(tx, &account)?.unwrap();
                let effects = restore_suspended(account, &mut row, now).expect("still on hold");
                assert_eq!(row.reset_effective_ms, Some(effective));
                assert!(effects.iter().any(|e| matches!(e, Effect::Notify(id, _) if *id == account)));
                assert!(effects.iter().any(|e| matches!(e, Effect::Mail(mail)
                    if mail.to == "alice@example.org" && mail.text.contains(&fsync_server::ids::format_time(effective)))));
                tables::account::T.put(tx, &account, &row)?;
                Ok::<_, StoreError>(((), effects))
            }).await.unwrap();
            env.server.run_maintenance_once().await;
            a.net.set_offline(false);
            let reset = a.sync.me().await.expect("restored").reset.unwrap();
            assert_eq!(reset.requested_at, first.requested_at);
            assert_eq!(
                reset.effective_at.0,
                u64::try_from(effective / 1000).unwrap()
            );

            env.advance(Duration::from_secs(6 * 86_400));
            env.server.run_maintenance_once().await;
            assert!(a.sync.me().await.unwrap().reset.is_some());
            if cancel {
                a.sync.recovery().cancel_reset().await.unwrap();
            }
            env.advance(Duration::from_secs(2 * 86_400));
            env.server.run_maintenance_once().await;
            let row = fsync_server::run_read(state.meta.clone(), move |tx| {
                tables::account::T.get(tx, &account)
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(row.status, if cancel { Row::Active } else { Row::Reset });
            if cancel {
                assert_eq!(row.reset_effective_ms, None);
            }
        }
    });
}

/// Regression for E-07 (C-18.11): after another device cancelled a reset, losing access past
/// the old date locks this device without deleting its keys. It works again once access is
/// restored, whether or not the cancellation reached it.
#[test]
fn cancelled_reset_keeps_other_devices() {
    use fsync_server::store::tables::{self, AccountStatus as Row};
    run_local(async {
        for heard in [true, false] {
            let env = TestEnv::default_env().await;
            let alice = env.person("alice@example.org");
            let b = env.account(&alice, "B", DeviceOpts::default()).await;
            let mut a = env
                .second_device(&b, "A", DeviceOpts::default(), KeyChoice::Primary)
                .await;
            let s = write_hello(&a, "notes", b"kept").await;
            let ready = a.sync.account_status();
            let account = a.account().0;
            let reset = b.sync.recovery().start_reset().await.expect("start");
            a.wait_event(|e| matches!(e, Event::ResetStarted { .. }))
                .await;
            assert!(matches!(
                a.sync.account_status(),
                AccountStatus::Reset { .. }
            ));
            let at = Some(reset.effective_at.0 * 1000);
            assert_eq!(b.sync.status().reset_at_ms, at);
            assert_eq!(a.sync.device_status(), ready);
            assert_eq!(a.sync.status().reset_at_ms, at);
            assert!(!a.sync.devices().removed().await.unwrap());
            a.sync.flush().await.unwrap();
            if !heard {
                a.net.set_offline(true);
            }
            b.sync.recovery().cancel_reset().await.expect("cancel");
            assert_eq!(b.sync.status().reset_at_ms, None);
            if heard {
                eventually(&[], "A hears of the cancellation", || async {
                    (a.sync.account_status() == ready && a.sync.status().reset_at_ms.is_none())
                        .then_some(())
                })
                .await;
            }

            // Its session runs out while it is away, so it needs a new one afterwards.
            a.net.set_offline(true);
            // Past the old date an administrator suspends the account. Drive refuses its
            // sign-in grants as well, which the dev issuer does not.
            env.advance(std::time::Duration::from_secs(8 * 86_400));
            env.server.run_maintenance_once().await;
            let set = |status: Row| {
                let meta = env.server.server().state().meta.clone();
                async move {
                    fsync_server::run_write(meta, move |tx| {
                        let k = tables::account::key(&account);
                        let mut row = tables::account::T.get(tx, &k)?.expect("account");
                        assert_eq!(row.reset_effective_ms, None);
                        row.status = status;
                        tables::account::T.put(tx, &k, &row)?;
                        Ok::<_, fsync_server::StoreError>(())
                    })
                    .await
                    .expect("set status")
                }
            };
            set(Row::Suspended).await;
            let refusal = a.net.on_http(Matcher::call(calls::CHAIN_GET), |_, resp| {
                let p = fsync_proto::Problem::new(fsync_proto::ErrorCode::Unauthorized, "no");
                resp.status = 401;
                resp.body = serde_json::to_vec(&p).expect("problem");
                fsync_e2e::Action::Keep
            });
            a.net.set_offline(false);
            a.wait_event(|e| match e {
                Event::DeviceRemoved => panic!("the device was wiped"),
                e => matches!(e, Event::DeviceVerificationRequired),
            })
            .await;
            assert_ne!(a.sync.account_status(), AccountStatus::NoAccount);

            a.net.remove(refusal);
            set(Row::Active).await;
            assert!(a.sync.me().await.expect("restored").reset.is_none());
            assert_eq!(a.sync.account_status(), ready);
            crate::util::put(&s, "/more.txt", b"more").await;
            a.flush().await;
            // Nothing was lost on disk either.
            drop(s);
            let a = a.restart(&env).await;
            assert_eq!(a.sync.account_status(), ready);
            let s = a.sync.space("notes").await.expect("space");
            assert_eq!(
                crate::util::read(&s, "/hello.txt").await.as_deref(),
                Some(&b"kept"[..])
            );
        }
    });
}

/// Regression: a self-enrollment cut before its `add-key` continues with the same device
/// after a restart. Another entry has followed by then, so the server no longer accepts
/// the ID token for it.
#[test]
fn interrupted_self_enrollment_resumes() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let e = env.account(&alice, "E", DeviceOpts::http_only()).await;
        let n = env.device(&alice, "N", DeviceOpts::http_only()).await;
        cut_append(&n.net, 1);
        assert!(n.sync.self_enroll(e.account()).await.is_err());
        assert_eq!(n.sync.account_status(), AccountStatus::NoAccount);
        e.sync.recovery().replace_master_key().await.unwrap();
        fsync_e2e::env::confirm_ceremony(&e.sync).await;

        let n = n.restart(&env).await;
        n.net.set_offline(false);
        assert_eq!(n.sync.account_status(), AccountStatus::NoAccount);
        n.sync.self_enroll(e.account()).await.expect("resume");
        let devices = e.sync.devices().list().await.unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().all(|d| d.keys.len() == 1));
        let s = n.sync.space("mine").await.expect("space");
        crate::util::put(&s, "/n.txt", b"self").await;
        n.flush().await;
    });
}

/// Lets `passed` chain appends through, loses the next one and stays offline.
pub(crate) fn cut_append(net: &fsync_e2e::TamperHandle, passed: usize) {
    let (seen, link) = (std::cell::Cell::new(0), net.clone());
    net.on_request(Matcher::call(calls::CHAIN_APPEND), move |_| {
        seen.set(seen.get() + 1);
        (seen.get() > passed).then(|| {
            link.set_offline(true);
            fsync_e2e::Pre::Fail(fsync_client::TransportError::Unavailable("cut".into()))
        })
    });
}

/// Regression: a device approved with its own key, interrupted before it added the key,
/// finishes after a restart, even once its request has expired.
#[test]
fn late_approval_with_own_key_resumes() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let e = env.account(&alice, "E", DeviceOpts::http_only()).await;
        let n = env.device(&alice, "N", DeviceOpts::http_only()).await;
        let request = n.sync.request_enrollment(KeyChoice::Own).await.unwrap();
        e.sync
            .devices()
            .approve(&request.enrollment_id, KeyChoice::Own)
            .await
            .unwrap();
        cut_append(&n.net, 0);
        // The wait itself continues through an outage. The app closes during it.
        let cut = async {
            while !n.net.is_offline() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            result = n.sync.await_enrollment() => panic!("finished offline: {result:?}"),
            () = cut => {}
        }
        env.advance(std::time::Duration::from_secs(16 * 60));
        let n = n.restart(&env).await;
        n.net.set_offline(false);
        assert!(matches!(
            n.sync.account_status(),
            AccountStatus::PendingEnrollment { .. }
        ));
        assert_eq!(
            n.sync.await_enrollment().await.unwrap(),
            EnrollmentOutcome::Approved {
                key: KeyChoice::Own
            }
        );
        let s = n.sync.space("mine").await.expect("space");
        crate::util::put(&s, "/n.txt", b"own").await;
        n.flush().await;
        assert_eq!(e.sync.devices().list().await.unwrap().len(), 2);
    });
}

/// Regression: a new master key whose blob was not uploaded is offered after a restart,
/// and recovers the account.
#[test]
fn interrupted_master_key_replacement_resumes() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env.person("alice@example.org");
        let e = env.account(&alice, "E", DeviceOpts::http_only()).await;
        let link = e.net.clone();
        e.net
            .on_request(Matcher::call(calls::MASTER_BLOB_PUT), move |_| {
                link.set_offline(true);
                Some(fsync_e2e::Pre::Fail(
                    fsync_client::TransportError::Unavailable("cut".into()),
                ))
            });
        assert!(e.sync.recovery().replace_master_key().await.is_err());
        assert!(matches!(
            e.sync.account_status(),
            AccountStatus::Ready { .. }
        ));
        let e = e.restart(&env).await;
        e.net.set_offline(false);
        e.sync.flush().await.unwrap();
        assert!(matches!(
            e.sync.account_status(),
            AccountStatus::MasterKeyUnconfirmed { .. }
        ));
        let key = e.sync.master_key_ceremony().unwrap().text.clone();
        fsync_e2e::env::confirm_ceremony(&e.sync).await;
        let r = env.device(&alice, "R", DeviceOpts::http_only()).await;
        r.sync.recover(&key).await.expect("the new key recovers");
    });
}
