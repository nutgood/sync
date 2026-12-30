//! End-to-end flows of the client core against the in-memory fake server (client.md
//! C-18.1–C-18.5, C-15, C-16, C-7).

use futures::future::{Either, FutureExt, select};
use pollster::block_on;

use crate::account::{AccountStatus, EnrollmentOutcome, KeyChoice, SignUpOutcome, master_groups};
use crate::error::{Error, TamperCheck};
use crate::events::Event;
use crate::host::{Host, HttpResponse};
use crate::inner::SpaceStatus;
use crate::meta::MetaValue;
use crate::store::memory::MemoryStore;
use crate::testing::fake::FakeServer;
use crate::testing::{TestClock, TestIdTokens, config, yield_now};
use crate::{NodeId, Sync};

pub(crate) fn open_with(
    server: &FakeServer,
    store: &MemoryStore,
    email: &str,
    label: &str,
    clock: TestClock,
) -> Sync {
    let host =
        Host::new(server.clone(), store.clone(), clock).with_id_tokens(TestIdTokens::new(email));
    block_on(Sync::open(config(label), host)).unwrap()
}

pub(crate) fn open(server: &FakeServer, store: &MemoryStore, email: &str, label: &str) -> Sync {
    open_with(server, store, email, label, server.clock.clone())
}

pub(crate) fn server() -> FakeServer {
    FakeServer::new(TestClock::new(1_800_000_000_000))
}

/// A second device of `a`'s account, enrolled with the primary key and caught up.
pub(crate) fn second_device(server: &FakeServer, a: &Sync, email: &str) -> Sync {
    let b = open(server, &MemoryStore::new(), email, "second");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    assert!(matches!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved { .. }
    ));
    block_on(b.flush()).unwrap();
    b
}

/// Signs up and confirms the master key; returns the FSMK1 text.
pub(crate) fn signed_up(sync: &Sync) -> String {
    let out = block_on(sync.sign_up()).unwrap();
    assert!(matches!(out, SignUpOutcome::Created { .. }));
    let c = sync.master_key_ceremony().unwrap();
    let text = c.text.clone();
    let groups: Vec<String> = master_groups(&text).iter().map(|s| s.to_string()).collect();
    let answers: Vec<(u8, String)> = c
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].clone()))
        .collect();
    block_on(sync.confirm_master_key(&answers)).unwrap();
    text
}

/// C-18.1 / C-6.8: sign-up creates the account, pins entry 0, and space operations are
/// refused until the ceremony is confirmed; wrong answers are rejected.
#[test]
fn sign_up_and_ceremony() {
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "alice@example.org", "laptop");
    assert_eq!(a.account_status(), AccountStatus::NoAccount);
    let out = block_on(a.sign_up()).unwrap();
    let SignUpOutcome::Created { account_id } = out else {
        panic!("created")
    };
    assert_eq!(
        a.account_status(),
        AccountStatus::MasterKeyUnconfirmed { account_id }
    );
    assert!(matches!(
        block_on(a.create_space("music")),
        Err(Error::MasterKeyNotConfirmed)
    ));
    let c = a.master_key_ceremony().unwrap();
    assert!(c.text.starts_with("FSMK1-"));
    let wrong = vec![
        (c.ask_groups[0], "ZZZZ".to_string()),
        (c.ask_groups[1], "ZZZZ".to_string()),
    ];
    assert!(matches!(
        block_on(a.confirm_master_key(&wrong)),
        Err(Error::InvalidArgument(_))
    ));
    let groups: Vec<String> = master_groups(&c.text)
        .iter()
        .map(|s| s.to_string())
        .collect();
    // C-6.8: the groups stay the same until an attempt fails; correct answers to groups
    // that were not asked for are rejected (spec 4.6).
    let c = a.master_key_ceremony().unwrap();
    assert_eq!(a.master_key_ceremony().unwrap().ask_groups, c.ask_groups);
    let unasked: Vec<(u8, String)> = (1u8..=15)
        .filter(|i| !c.ask_groups.contains(i))
        .take(2)
        .map(|i| (i, groups[usize::from(i) - 1].clone()))
        .collect();
    assert!(matches!(
        block_on(a.confirm_master_key(&unasked)),
        Err(Error::InvalidArgument(_))
    ));
    let c = a.master_key_ceremony().unwrap();
    let ok: Vec<(u8, String)> = c
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].to_lowercase()))
        .collect();
    block_on(a.confirm_master_key(&ok)).unwrap();
    assert!(a.master_key_ceremony().is_none());
    assert!(
        matches!(a.account_status(), AccountStatus::Ready { account_id: x, .. } if x == account_id)
    );
    // The verified email is stored (C-18.1 step 9).
    assert_eq!(block_on(a.me()).unwrap().email, "alice@example.org");
    // Reopen without network: identity restored (C-3.1).
    drop(a);
    let a2 = open(&srv, &store, "alice@example.org", "laptop");
    assert!(matches!(a2.account_status(), AccountStatus::Ready { .. }));
}

/// A crash after the server committed but before we got the response
/// must leave the same account, device and backup ceremony usable.
#[test]
fn sign_up_lost_reply_resumes_exact_request() {
    use std::{cell::RefCell, rc::Rc};
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "casey@example.org", "home");
    let sent = Rc::new(RefCell::new(Vec::new()));
    let seen = sent.clone();
    srv.set_break_after(move |req| {
        if !req.url.ends_with("/v1/accounts") {
            return false;
        }
        let key = req.header("idempotency-key").unwrap().to_owned();
        let mut requests = seen.borrow_mut();
        requests.push((key, req.body.clone()));
        requests.len() == 1
    });
    assert!(matches!(block_on(a.sign_up()), Err(Error::Offline)));
    drop(a);
    let b = open(&srv, &store, "casey@example.org", "home");
    signed_up(&b);
    let requests = sent.borrow();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0.len(), 32);
    assert!(requests[0] == requests[1]);
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
}

/// C-22 SI-13: a second sign-up of a bound identity reports the existing account.
#[test]
fn sign_up_existing_identity() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "bob@example.org", "a");
    let SignUpOutcome::Created { account_id } = block_on(a.sign_up()).unwrap() else {
        panic!()
    };
    let b = open(&srv, &MemoryStore::new(), "bob@example.org", "b");
    assert_eq!(
        block_on(b.sign_up()).unwrap(),
        SignUpOutcome::AccountExists {
            account_id: Some(account_id)
        }
    );
    assert_eq!(b.account_status(), AccountStatus::NoAccount);
}

/// C-18.5, C-16, C-9: a new space is verified, its naming intent is signed, sent,
/// verified from the log and removed from the outbox; `space(name)` finds it again.
#[test]
fn create_space_and_flush() {
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "carol@example.org", "laptop");
    signed_up(&a);
    let mut ev = a.events();
    let s = block_on(a.create_space("music")).unwrap();
    assert_eq!(block_on(s.pending()).unwrap().len(), 1);
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert_eq!(srv.log_len(&s.id()), 1);
    let info = block_on(s.info()).unwrap();
    assert_eq!(info.seq, 1);
    assert_eq!(info.name.as_deref(), Some("music"));
    assert_eq!(info.keyring_n, 1);
    let mut committed = false;
    while let Some(e) = ev.try_next() {
        if matches!(e, Event::WriteCommitted { seq: 1, .. }) {
            committed = true;
        }
    }
    assert!(committed);
    assert_eq!(block_on(a.space("music")).unwrap().id(), s.id());
    // A metadata transaction on the root (reserved names refused).
    let mut tx = s.tx();
    tx.meta_set(NodeId([0; 16]), "fsync.x", MetaValue::Int(1));
    assert!(matches!(
        block_on(tx.commit()),
        Err(Error::InvalidArgument(_))
    ));
    let mut tx = s.tx();
    tx.meta_set(NodeId([0; 16]), "color", MetaValue::Text("blue".into()));
    block_on(tx.commit()).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 2);
    // Members.
    let m = block_on(s.members()).unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].role, crate::Role::Owner);
    // Reopen: the verified state is restored and sync continues.
    drop((a, s));
    let a = open(&srv, &store, "carol@example.org", "laptop");
    let s = block_on(a.space("music")).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 2);
}

/// C-18.2: a second device asks, the first approves with the primary key, the second
/// unwraps the grant, follows the space and verifies its log; `space(name)` finds the
/// space by its root name.
#[test]
fn enrollment_and_second_device() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "dan@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("photos")).unwrap();
    block_on(a.flush()).unwrap();

    let b = open(&srv, &MemoryStore::new(), "dan@example.org", "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    assert!(matches!(
        b.account_status(),
        AccountStatus::PendingEnrollment { .. }
    ));
    let pending = block_on(a.devices().pending()).unwrap();
    assert_eq!(pending.len(), 1);
    // C-6.5: both devices compute the same fingerprint.
    assert_eq!(pending[0].fingerprint, pe.fingerprint);
    assert_eq!(pending[0].code, pe.code);
    for (code, fingerprint) in [
        ("wrong", pe.fingerprint.as_str()),
        (pe.code.as_str(), "wrong"),
    ] {
        assert!(
            block_on(a.devices().approve_checked(
                &pe.enrollment_id,
                KeyChoice::Primary,
                code,
                fingerprint
            ))
            .is_err()
        );
    }
    // A refreshed request may have the same keys and code but describe a
    // different application. No signed entry should be created in that case.
    let original = &pending[0];
    let mismatches: [fn(&mut crate::EnrollmentRequest); 6] = [
        |r| r.client_id.push_str("-other"),
        |r| r.namespace.push_str(".other"),
        |r| r.device_label = Some("different label".into()),
        |r| r.requested_key = KeyChoice::Own,
        |r| r.code.clear(),
        |r| r.fingerprint.clear(),
    ];
    for change in mismatches {
        let mut stale = original.clone();
        change(&mut stale);
        assert!(matches!(
            block_on(a.devices().approve_request(&stale, KeyChoice::Primary)),
            Err(Error::InvalidArgument(_))
        ));
    }
    assert_eq!(block_on(a.devices().pending()).unwrap(), pending);
    block_on(a.devices().approve_request(original, KeyChoice::Primary)).unwrap();
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Primary
        }
    );
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space("photos")).unwrap();
    assert_eq!(bs.id(), s.id());
    let followed = b.followed_spaces().unwrap();
    assert_eq!(followed.len(), 1);
    assert_eq!(followed[0].space_id, s.id());
    assert_eq!(followed[0].role, crate::Role::Owner);
    assert_eq!(block_on(bs.info()).unwrap().seq, 1);
    let devs = block_on(a.devices().list()).unwrap();
    assert_eq!(devs.len(), 2);
    assert_eq!(devs.iter().filter(|d| d.this_device).count(), 1);
    // B writes, A reads it.
    let mut tx = bs.tx();
    tx.meta_set(NodeId([0; 16]), "by", MetaValue::Text("phone".into()));
    block_on(tx.commit()).unwrap();
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 2);
}

/// C-18.2 with an own key: the new device creates and registers its own account key.
#[test]
fn enrollment_with_own_key() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "erin@example.org", "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), "erin@example.org", "tablet");
    let pe = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Own)).unwrap();
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Own
        }
    );
    let devs = block_on(b.devices().list()).unwrap();
    let me = devs.iter().find(|d| d.this_device).unwrap();
    assert_eq!(me.keys.len(), 1);
    // B can create its own space with its own key (C-18.5 step 2).
    let s = block_on(b.create_space("notes")).unwrap();
    block_on(b.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 1);
}

/// C-18.2: a declined request ends as `Declined`.
#[test]
fn enrollment_declined() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "fay@example.org", "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), "fay@example.org", "tablet");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().decline(&pe.enrollment_id)).unwrap();
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Declined
    );
    assert_eq!(b.account_status(), AccountStatus::NoAccount);
}

/// C-18.3: self-enrollment with a key of its own.
#[test]
fn self_enrollment() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "gus@example.org", "laptop");
    signed_up(&a);
    let AccountStatus::Ready { account_id, .. } = a.account_status() else {
        panic!()
    };
    let b = open(&srv, &MemoryStore::new(), "gus@example.org", "kiosk");
    block_on(b.self_enroll(account_id)).unwrap();
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
    assert_eq!(block_on(a.devices().list()).unwrap().len(), 2);
}

#[test]
fn a_saved_master_key_replacement_waits_for_local_pairing() {
    use crate::account::onboard::{load_replacement, prepare_master_key, resume_master_key};
    use crate::store::IdentityState;

    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "pair@example.org", "laptop");
    signed_up(&a);
    let b = second_device(&srv, &a, "pair@example.org");
    let inner = &b.inner;
    let id = inner.ready_identity().unwrap();
    let saved = block_on(prepare_master_key(inner, &id)).unwrap();

    // Recreate an older client's interrupted upgrade. The chain has the
    // primary grant, but the local enrollment commit has not run yet.
    inner.identity_rec.borrow_mut().as_mut().unwrap().state = IdentityState::Plaintext;
    block_on(resume_master_key(inner)).unwrap();
    assert!(b.plaintext_only());
    assert!(b.master_key_ceremony().is_none());
    assert!(block_on(load_replacement(inner)).unwrap().as_ref() == Some(&saved));

    inner.identity_rec.borrow_mut().as_mut().unwrap().state = IdentityState::Ready;
    block_on(resume_master_key(inner)).unwrap();
    assert!(b.master_key_ceremony().unwrap().text == saved.master);
    assert!(block_on(load_replacement(inner)).unwrap().is_none());
}

/// C-18.4 / spec 4.6: recovery with the master key enrolls a new device holding the
/// primary key; a wrong key is refused; after `replace_master_key` only the new one works.
#[test]
fn recovery_and_master_key_replacement() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "hal@example.org", "laptop");
    let text = signed_up(&a);
    let s = block_on(a.create_space("docs")).unwrap();
    block_on(a.flush()).unwrap();

    let r = open(&srv, &MemoryStore::new(), "hal@example.org", "new");
    let other = {
        let mk = fsync_crypto::secret::MasterKey::generate().unwrap();
        mk.to_display_string().to_string()
    };
    assert!(matches!(
        block_on(r.recover(&other)),
        Err(Error::InvalidArgument(_))
    ));
    let rec = block_on(r.recover(&text)).unwrap();
    assert_eq!(rec.other_devices.len(), 1);
    block_on(r.flush()).unwrap();
    assert_eq!(block_on(r.space("docs")).unwrap().id(), s.id());

    // Replace the master key on the first device.
    let c = block_on(a.recovery().replace_master_key()).unwrap();
    assert!(matches!(
        a.account_status(),
        AccountStatus::MasterKeyUnconfirmed { .. }
    ));
    let r2 = open(&srv, &MemoryStore::new(), "hal@example.org", "newer");
    assert!(matches!(
        block_on(r2.recover(&text)),
        Err(Error::InvalidArgument(_))
    ));
    let r3 = open(&srv, &MemoryStore::new(), "hal@example.org", "newest");
    block_on(r3.recover(&c.text)).unwrap();
}

/// C-9.4 / spec 2.3: a server that serves a log record whose head does not chain faults
/// the space on the reading device, with a `Tamper` event; the fault persists.
#[test]
fn malicious_log_faults_space() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ivy@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let b = open(&srv, &MemoryStore::new(), "ivy@example.org", "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    block_on(b.await_enrollment()).unwrap();
    // Rewrite the head of every served log record.
    srv.set_tamper(|req, resp| {
        if req.url.contains("/log?") && resp.status == 200 && !resp.body.is_empty() {
            // LogRecord = [seq, head(bstr 32), batch]: 0x83, seq, 0x58 0x20, head...
            if let Some(p) = resp.body.windows(2).position(|w| w == [0x58, 0x20]) {
                resp.body[p + 2] ^= 0xff;
            }
        }
    });
    let mut ev = b.events();
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(s.id())).unwrap();
    match bs.status() {
        SpaceStatus::Faulted(r) => assert_eq!(r.check, TamperCheck::HeadChain),
        other => panic!("expected fault, got {other:?}"),
    }
    let mut tamper = false;
    while let Some(e) = ev.try_next() {
        if matches!(e, Event::Tamper { .. }) {
            tamper = true;
        }
    }
    assert!(tamper);
    assert!(b.status().faulted.contains(&s.id()));
    srv.clear_tamper();
}

/// C-9.4: a server reporting a lower seq than verified is `LogRollback`.
#[test]
fn rollback_detected() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "jo@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let sid = s.id().to_hex();
    srv.set_tamper(move |req, resp| {
        if req.url.ends_with(&format!("/v1/spaces/{sid}")) && resp.status == 200 {
            let mut v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
            v["seq"] = serde_json::json!(0);
            resp.body = serde_json::to_vec(&v).unwrap();
        }
    });
    block_on(a.flush()).unwrap();
    match s.status() {
        SpaceStatus::Faulted(r) => assert_eq!(r.check, TamperCheck::LogRollback),
        other => panic!("expected fault, got {other:?}"),
    }
}

/// C-7.3 / C-17.4: `unauthorized` on a request opens a new session and retries once.
#[test]
fn session_reopened_on_unauthorized() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "kim@example.org", "laptop");
    signed_up(&a);
    srv.drop_sessions();
    assert_eq!(block_on(a.me()).unwrap().email, "kim@example.org");
    // Expiry: the refresh margin opens a new session before the old one expires.
    srv.set_session_ms(600_000);
    srv.drop_sessions();
    block_on(a.me()).unwrap();
    srv.clock.advance(500_000);
    block_on(a.me()).unwrap();
}

/// C-7.2: a client clock 10 minutes behind is corrected by the server's `Date`.
#[test]
fn clock_skew_corrected() {
    let srv = server();
    let skewed = TestClock::new(srv.clock.now.get() - 600_000);
    let a = open_with(
        &srv,
        &MemoryStore::new(),
        "lee@example.org",
        "laptop",
        skewed,
    );
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 1);
}

/// C-16.5: a queued intent can be cancelled; a sent one cannot.
#[test]
fn cancel_pending() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "max@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    let p = block_on(s.pending()).unwrap();
    block_on(s.cancel_pending(p[0].intent)).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert!(matches!(
        block_on(s.cancel_pending(p[0].intent)),
        Err(Error::NotFound)
    ));
    block_on(a.flush()).unwrap();
    assert_eq!(srv.log_len(&s.id()), 0);
}

/// C-15.4 / C-16: `run()` in long-poll mode flushes the outbox and stops on shutdown.
#[test]
fn run_loop_long_poll() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "nia@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    let run = a.run();
    let driver = async {
        for _ in 0..10_000 {
            if a.status().pending_batches == 0 && srv.log_len(&s.id()) == 1 {
                break;
            }
            yield_now().await;
        }
        let mut tx = s.tx();
        tx.meta_set(NodeId([0; 16]), "n", MetaValue::Int(2));
        tx.commit().await.unwrap();
        for _ in 0..10_000 {
            if a.status().pending_batches == 0 && srv.log_len(&s.id()) == 2 {
                break;
            }
            yield_now().await;
        }
        a.shutdown();
    };
    let r = block_on(async {
        match select(run, Box::pin(driver)).await {
            Either::Left((r, _)) => r,
            Either::Right((_, run)) => run.await,
        }
    });
    r.unwrap();
    assert_eq!(srv.log_len(&s.id()), 2);
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 2);
}

/// `sign_out` ends the session; the next request opens a new one.
#[test]
fn sign_out() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ola@example.org", "laptop");
    signed_up(&a);
    block_on(a.sign_out()).unwrap();
    block_on(a.me()).unwrap();
}

/// C-15.2 / C-7.4: realtime mode: handshake, catch-up, SUBSCRIBE from the verified
/// positions, and pushed BATCHES verified as they arrive.
#[test]
fn realtime_pushes() {
    let srv = server();
    srv.enable_realtime();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "pia@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let b = open(&srv, &MemoryStore::new(), "pia@example.org", "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    block_on(b.await_enrollment()).unwrap();
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(s.id())).unwrap();

    // A runs in realtime mode.
    let mut cfg = config("laptop");
    cfg.policy.use_realtime = true;
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("pia@example.org"));
    let a = block_on(Sync::open(cfg, host)).unwrap();
    let sa = block_on(a.space_by_id(s.id())).unwrap();
    let run = a.run();
    let driver = async {
        for _ in 0..1000 {
            if a.status().realtime {
                break;
            }
            yield_now().await;
        }
        assert!(a.status().realtime);
        let mut tx = bs.tx();
        tx.meta_set(NodeId([0; 16]), "pushed", MetaValue::Bool(true));
        tx.commit().await.unwrap();
        b.flush().await.unwrap();
        for _ in 0..10_000 {
            if sa.info().await.map(|i| i.seq).unwrap_or(0) == 2 {
                break;
            }
            yield_now().await;
        }
        a.shutdown();
    };
    block_on(async {
        match select(run, Box::pin(driver)).await {
            Either::Left((r, _)) => r,
            Either::Right((_, run)) => run.await,
        }
    })
    .unwrap();
    assert_eq!(block_on(sa.info()).unwrap().seq, 2);
    assert!(srv.rt_connects() >= 1);
}

/// C-15.4: a host without realtime falls back to long-polling.
#[test]
fn realtime_unsupported_falls_back() {
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "quinn@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    let mut cfg = config("laptop");
    cfg.policy.use_realtime = true;
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("quinn@example.org"));
    let a = block_on(Sync::open(cfg, host)).unwrap();
    let run = a.run();
    let driver = async {
        for _ in 0..10_000 {
            if a.status().pending_batches == 0 && srv.log_len(&s.id()) == 1 {
                break;
            }
            yield_now().await;
        }
        a.shutdown();
    };
    block_on(async {
        match select(run, Box::pin(driver)).await {
            Either::Left((r, _)) => r,
            Either::Right((_, run)) => run.await,
        }
    })
    .unwrap();
    assert_eq!(srv.log_len(&s.id()), 1);
    assert_eq!(srv.rt_connects(), 0);
}

/// The network may block only upgrades. HTTP drains the queue and a
/// later successful probe restores pushes without a user action.
#[test]
fn realtime_blocked_polls_then_recovers() {
    let srv = server();
    srv.enable_realtime();
    srv.block_upgrades(true);
    let store = MemoryStore::new();
    let email = "poll@example.org";
    let a = open(&srv, &store, email, "desktop");
    signed_up(&a);
    let s = block_on(a.create_space("offline")).unwrap();
    let mut cfg = config("desktop");
    cfg.policy.use_realtime = true;
    let host =
        Host::new(srv.clone(), store, srv.clock.clone()).with_id_tokens(TestIdTokens::new(email));
    let device = block_on(Sync::open(cfg, host)).unwrap();
    let driver = async {
        for _ in 0..10_000 {
            if device.status().pending_batches == 0 && srv.log_len(&s.id()) == 1 {
                break;
            }
            yield_now().await;
        }
        assert_eq!(srv.log_len(&s.id()), 1);
        assert!(device.status().online && !device.status().realtime);
        assert_eq!(srv.rt_connects(), 0);
        srv.block_upgrades(false);
        for _ in 0..10_000 {
            if device.status().realtime {
                break;
            }
            yield_now().await;
        }
        assert!(device.status().online && device.status().realtime);
        device.shutdown();
    };
    block_on(async {
        let (result, ()) = futures::join!(device.run(), driver);
        result
    })
    .unwrap();
    assert_eq!(srv.rt_connects(), 1);
    assert_eq!(srv.log_len(&s.id()), 1);
}

/// spec 6.5 step 5: a server that replays a committed batch at a new position is caught
/// (the device_seq does not continue).
#[test]
fn replayed_batch_faults() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "rae@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let first = srv.log_bytes(&s.id(), 0);
    srv.inject_batch(&s.id(), first);
    block_on(a.flush()).unwrap();
    match s.status() {
        SpaceStatus::Faulted(r) => assert_eq!(r.check, TamperCheck::DeviceSeq),
        other => panic!("expected fault, got {other:?}"),
    }
}

/// C-7.1: `signin_required` when opening a session asks the host for a fresh ID token and
/// retries once.
#[test]
fn signin_required_retries_with_fresh_token() {
    let srv = server();
    let tokens = TestIdTokens::new("sam@example.org");
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone())
        .with_id_tokens(tokens.clone());
    let a = block_on(Sync::open(config("laptop"), host)).unwrap();
    signed_up(&a);
    let once = std::rc::Rc::new(core::cell::Cell::new(true));
    let o = once.clone();
    srv.set_tamper(move |req, resp| {
        if req.url.ends_with("/v1/sessions") && o.get() {
            o.set(false);
            let p = fsync_proto::Problem::new(fsync_proto::ErrorCode::SigninRequired, "fresh");
            resp.status = 401;
            resp.body = serde_json::to_vec(&p).unwrap();
        }
    });
    srv.drop_sessions();
    block_on(a.me()).unwrap();
    assert!(!once.get());
    assert_eq!(tokens.fresh_calls.get(), 1);
}

/// C-7.1: `unavailable` when opening a session (e.g. the identity provider does not answer)
/// says nothing about the device. The loop backs off and opens a session later.
#[test]
fn an_unavailable_session_does_not_question_the_device() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "uma@example.org", "laptop");
    signed_up(&a);
    let mut events = a.events();
    let refusals = std::rc::Rc::new(core::cell::Cell::new(3));
    let left = refusals.clone();
    srv.set_intercept(move |req| {
        if !req.url.ends_with("/v1/sessions") || left.get() == 0 {
            return None;
        }
        left.set(left.get() - 1);
        let p = fsync_proto::Problem::new(fsync_proto::ErrorCode::Unavailable, "no keys");
        Some(HttpResponse {
            status: 503,
            headers: vec![],
            body: serde_json::to_vec(&p).unwrap(),
        })
    });
    srv.drop_sessions();
    let driver = async {
        for _ in 0..10_000 {
            if refusals.get() == 0 && a.me().await.is_ok() {
                break;
            }
            yield_now().await;
        }
        a.shutdown();
    };
    block_on(async {
        match select(a.run(), Box::pin(driver)).await {
            Either::Left((r, _)) => r,
            Either::Right((_, run)) => run.await,
        }
    })
    .unwrap();
    assert_eq!(refusals.get(), 0);
    assert!(matches!(a.account_status(), AccountStatus::Ready { .. }));
    while let Some(Some(event)) = events.next().now_or_never() {
        assert_ne!(event, Event::DeviceVerificationRequired);
        assert_ne!(event, Event::DeviceRemoved);
    }
}

/// C-7.1: `unauthorized` when opening a session → the own chain is re-read; a removed
/// device wipes its secrets and goes to `NoAccount`.
#[test]
fn removed_device_goes_to_no_account() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "tia@example.org", "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), "tia@example.org", "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    block_on(b.await_enrollment()).unwrap();
    let AccountStatus::Ready {
        device_id: bd,
        account_id,
    } = b.account_status()
    else {
        panic!()
    };
    // A removes B (the chain part of C-14.4).
    let inner = a.inner.clone();
    let id = inner.identity().unwrap();
    block_on(crate::account::build::append_entry(
        &inner,
        &account_id,
        crate::api::Auth::Session,
        &crate::account::build::EntrySigner::Device(id.device_id(), &id.creds.keys.sig),
        |_| Ok(crate::account::build::remove_device_body(&bd)),
    ))
    .unwrap();
    srv.drop_sessions();
    let run = b.run();
    let driver = async {
        for _ in 0..10_000 {
            if b.account_status() == AccountStatus::NoAccount {
                break;
            }
            yield_now().await;
        }
        b.shutdown();
    };
    block_on(async {
        match select(run, Box::pin(driver)).await {
            Either::Left((r, _)) => r,
            Either::Right((_, run)) => run.await,
        }
    })
    .unwrap();
    assert_eq!(b.account_status(), AccountStatus::NoAccount);
}

fn refused(status: u16, code: fsync_proto::ErrorCode, kind: &str) -> crate::host::HttpResponse {
    let mut p = fsync_proto::Problem::new(code, "refused");
    p.r#type.push_str(kind);
    crate::host::HttpResponse {
        status,
        headers: Vec::new(),
        body: serde_json::to_vec(&p).unwrap(),
    }
}

/// `GET /v1/me` reports a reset that takes effect at `ms`, or none.
pub(crate) fn report_reset(srv: &FakeServer, ms: Option<u64>) {
    srv.set_tamper(move |req, resp| {
        if req.url.ends_with("/v1/me") && resp.status == 200 {
            let mut me: fsync_proto::api::Me = serde_json::from_slice(&resp.body).unwrap();
            me.reset = ms.map(|ms| fsync_proto::api::ResetInfo {
                requested_at: fsync_proto::json::Time(0),
                effective_at: fsync_proto::json::Time(ms / 1000),
            });
            resp.body = serde_json::to_vec(&me).unwrap();
        }
    });
}

const DAY_MS: u64 = 86_400_000;

/// C-18.11: a remembered reset time and a refusal do not prove that the reset took effect.
/// Suspending the account, ending its sessions or an outage look the same.
#[test]
fn refusal_after_a_remembered_reset_keeps_the_device() {
    use fsync_proto::ErrorCode;
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "rae@example.org", "laptop");
    signed_up(&a);
    let ready = a.account_status();
    // Whole seconds, as on the wire.
    let at = (srv.clock.now.get() / 1000) * 1000 + 7 * DAY_MS;
    report_reset(&srv, Some(at));
    block_on(crate::sync_loop::handle_notify(
        &a.inner,
        "reset_started",
        "",
    ))
    .unwrap();
    assert_eq!(
        a.account_status(),
        AccountStatus::Reset {
            effective_at_ms: at
        }
    );
    // Another device cancels it and this one never hears of that.
    srv.clock.now.set(at + DAY_MS);
    srv.drop_sessions();
    for (status, code) in [
        (401, ErrorCode::Unauthorized),
        // Accounts are never deleted, so this is another instance or a proxy.
        (404, ErrorCode::NotFound),
    ] {
        srv.set_intercept(move |req| {
            Some(if req.url.contains("/chain") {
                refused(status, code.clone(), "")
            } else {
                refused(401, ErrorCode::Unauthorized, "")
            })
        });
        let mut events = a.events();
        assert!(block_on(a.devices().removed()).is_err());
        assert_eq!(events.try_next(), Some(Event::DeviceVerificationRequired));
        assert!(a.inner.identity().is_ok());
    }
    // Access is restored: the same device continues and forgets the cancelled reset.
    srv.set_intercept(|_| None);
    report_reset(&srv, None);
    assert!(!block_on(a.devices().removed()).unwrap());
    assert_eq!(a.account_status(), ready);
    block_on(a.create_space("after")).unwrap();
    block_on(a.flush()).unwrap();
    drop(a);
    let a = open(&srv, &store, "rae@example.org", "laptop");
    assert_eq!(a.account_status(), ready);
}

/// C-18.11: the server names a reset that took effect. The device then clears its identity,
/// also when it restarted or was offline and never learned the date.
#[test]
fn confirmed_reset_clears_the_device() {
    for known in [true, false] {
        let srv = server();
        let store = MemoryStore::new();
        let a = open(&srv, &store, "rob@example.org", "laptop");
        signed_up(&a);
        if known {
            report_reset(&srv, Some(srv.clock.now.get() + 7 * DAY_MS));
            block_on(a.me()).unwrap();
            assert!(matches!(a.account_status(), AccountStatus::Reset { .. }));
        }
        srv.drop_sessions();
        srv.set_intercept(|req| {
            let kind = if req.url.contains("/chain") {
                ":account_reset"
            } else {
                ""
            };
            Some(refused(401, fsync_proto::ErrorCode::Unauthorized, kind))
        });
        assert!(block_on(a.devices().removed()).unwrap());
        assert_eq!(a.account_status(), AccountStatus::NoAccount);
    }
}

/// C-18.11: every `GET /v1/me` replaces the remembered reset, and hosts learn of a
/// cancellation as a status change.
#[test]
fn cancelled_reset_is_forgotten() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
    signed_up(&a);
    let ready = a.account_status();
    for by_notification in [true, false] {
        report_reset(&srv, Some(srv.clock.now.get() + 7 * DAY_MS));
        block_on(a.me()).unwrap();
        assert!(matches!(a.account_status(), AccountStatus::Reset { .. }));
        report_reset(&srv, None);
        let mut events = a.events();
        if by_notification {
            block_on(crate::sync_loop::handle_notify(
                &a.inner,
                "reset_started",
                "",
            ))
            .unwrap();
        } else {
            block_on(a.me()).unwrap();
        }
        assert_eq!(a.account_status(), ready);
        assert!(matches!(events.try_next(), Some(Event::StatusChanged(_))));
        assert_eq!(events.try_next(), None);
    }
}

/// C-17.4 `stale_keyring` on a log append: fetch the keyring, re-sign, resend.
#[test]
fn stale_keyring_resigns() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "uma@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    let once = std::rc::Rc::new(core::cell::Cell::new(true));
    let o = once.clone();
    srv.set_intercept(move |req| {
        if req.url.ends_with("/log") && o.get() {
            o.set(false);
            return Some(problem_resp(fsync_proto::ErrorCode::StaleKeyring));
        }
        None
    });
    block_on(a.flush()).unwrap();
    assert!(!once.get());
    assert_eq!(srv.log_len(&s.id()), 1);
    assert!(block_on(s.pending()).unwrap().is_empty());
}

pub(crate) fn problem_resp(code: fsync_proto::ErrorCode) -> crate::host::HttpResponse {
    let p = fsync_proto::Problem::new(code, "x");
    crate::host::HttpResponse {
        status: p.status,
        headers: Vec::new(),
        body: serde_json::to_vec(&p).unwrap(),
    }
}

#[test]
fn trash_retry_after_restart_uses_the_same_signed_page_and_never_falls_back() {
    let srv = server();
    let store = MemoryStore::new();
    let user = "survey@example.org";
    let a = open(&srv, &store, user, "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    let file = block_on(s.mkdir("/test")).unwrap();
    let node = file.id();
    block_on(file.delete()).unwrap();
    let plan = block_on(s.plan_trash(&[node])).unwrap();
    let once = std::rc::Rc::new(core::cell::Cell::new(true));
    let bad = once.clone();
    srv.set_tamper(move |req, resp| {
        if req.url.ends_with("/trash/log") && bad.replace(false) {
            assert_eq!(resp.status, 200);
            *resp = problem_resp(fsync_proto::ErrorCode::Unavailable);
        }
    });
    let before = srv.log_len(&s.id());
    assert!(block_on(s.discard_trash(plan)).is_err());
    assert!(!once.get());
    assert_eq!(srv.log_len(&s.id()), before + 1);
    drop((file, s, a));
    srv.set_intercept(|req| {
        if req.method == crate::host::Method::Post && req.url.ends_with("/log") {
            assert!(req.url.ends_with("/trash/log"));
        }
        None
    });
    let a = open(&srv, &store, user, "laptop");
    let s = block_on(a.space("files")).unwrap();
    block_on(s.flush()).unwrap();
    assert_eq!(srv.log_len(&s.id()), before + 1);
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert!(
        block_on(block_on(s.directory()).unwrap().entry(node))
            .unwrap()
            .discarded()
    );
}

#[test]
fn unsupported_trash_endpoint_leaves_the_item_restorable() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "survey@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    let file = block_on(s.mkdir("/test")).unwrap();
    block_on(file.delete()).unwrap();
    let plan = block_on(s.plan_trash(&[file.id()])).unwrap();
    let before = srv.log_len(&s.id());
    srv.set_intercept(|req| {
        req.url
            .ends_with("/trash/log")
            .then(|| problem_resp(fsync_proto::ErrorCode::NotFound))
    });
    assert!(block_on(s.discard_trash(plan)).is_err());
    assert_eq!(srv.log_len(&s.id()), before);
    assert!(block_on(s.pending()).unwrap().is_empty());
    block_on(file.restore_from_trash()).unwrap();
    block_on(s.flush()).unwrap();
    assert!(block_on(s.node("/test")).unwrap().is_some());
}

/// C-16.4: `quota_exceeded` blocks the intent (event, status), `retry_blocked` resumes.
#[test]
fn quota_blocks_and_retry() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "val@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    let on = std::rc::Rc::new(core::cell::Cell::new(true));
    let o = on.clone();
    srv.set_intercept(move |req| {
        (req.url.ends_with("/log") && req.method == crate::host::Method::Post && o.get())
            .then(|| problem_resp(fsync_proto::ErrorCode::QuotaExceeded))
    });
    let mut ev = a.events();
    block_on(a.flush()).unwrap();
    let p = block_on(s.pending()).unwrap();
    assert_eq!(p[0].state, "blocked");
    assert_eq!(p[0].blocked, Some(fsync_proto::ErrorCode::QuotaExceeded));
    assert_eq!(a.status().blocked.len(), 1);
    let mut blocked = false;
    while let Some(e) = ev.try_next() {
        if matches!(e, Event::WriteBlocked { .. }) {
            blocked = true;
        }
    }
    assert!(blocked);
    on.set(false);
    block_on(a.retry_blocked()).unwrap();
    block_on(a.flush()).unwrap();
    assert!(block_on(s.pending()).unwrap().is_empty());
    assert!(a.status().blocked.is_empty());
}

/// C-5.4: an unknown higher schema version refuses to open; C-5.5: unreferenced
/// `Pending` blobs are collected at open.
#[test]
fn schema_and_blob_collection() {
    use crate::host::{BlobKind, LocalStore};
    let srv = server();
    let store = MemoryStore::new();
    block_on(store.blob_put(BlobKind::Pending, &[1; 32], b"orphan")).unwrap();
    let a = open(&srv, &store, "wes@example.org", "laptop");
    assert_eq!(
        block_on(store.blob_get(BlobKind::Pending, &[1; 32])).unwrap(),
        None
    );
    drop(a);
    let mut b = crate::host::WriteBatch::default();
    b.put(
        crate::store::table::META,
        crate::store::meta_key::SCHEMA,
        crate::store::encode_uint(2),
    );
    block_on(store.commit(b)).unwrap();
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone());
    assert!(matches!(
        block_on(Sync::open(config("x"), host)),
        Err(Error::Store(crate::host::StoreError::Corrupt(_)))
    ));
}

/// C-6.4: `chain_conflict` → refetch, rebuild against the new head, retry.
#[test]
fn chain_conflict_rebuilds() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "xia@example.org", "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), "xia@example.org", "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
    // Another device appends first: A's pinned head is now stale.
    let c = open(&srv, &MemoryStore::new(), "xia@example.org", "kiosk");
    let AccountStatus::Ready { account_id, .. } = a.account_status() else {
        panic!()
    };
    block_on(c.self_enroll(account_id)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Own)).unwrap();
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Own
        }
    );
    assert_eq!(block_on(a.devices().list()).unwrap().len(), 3);
}

/// C-17.1: a transport failure after the server committed a batch is outcome unknown; the
/// intent stays until the batch is verified in the log, and it is committed once.
#[test]
fn outcome_unknown_resends_same_bytes() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "yan@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    let once = std::rc::Rc::new(core::cell::Cell::new(true));
    let o = once.clone();
    srv.set_break_after(move |req| {
        let hit = req.url.ends_with("/log") && req.method == crate::host::Method::Post && o.get();
        if hit {
            o.set(false);
        }
        hit
    });
    let sent_before = srv.state.borrow().log.len();
    block_on(a.flush()).unwrap();
    assert!(!once.get());
    assert_eq!(srv.log_len(&s.id()), 1);
    assert!(block_on(s.pending()).unwrap().is_empty());
    // The lost append was found committed when the log was verified (C-9.6): no
    // duplicate was appended.
    let posts = srv.state.borrow().log[sent_before..]
        .iter()
        .filter(|(m, p)| *m == crate::host::Method::Post && p.ends_with("/log"))
        .count();
    assert_eq!(posts, 1);
}

/// C-2.12: a batch signed without sending is genuine (it verifies when served), and its
/// replay at a later position is caught (spec 6.5 step 5).
#[cfg(feature = "test-hooks")]
#[test]
fn debug_signed_batch_replay() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "zed@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let b = block_on(s.debug_sign_batch_without_sending(vec![(
        NodeId([0; 16]),
        "k".into(),
        Some(MetaValue::Int(1)),
    )]))
    .unwrap();
    srv.inject_batch(&s.id(), b.clone());
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(a.debug_state(s.id())).unwrap().seq, 2);
    srv.inject_batch(&s.id(), b);
    block_on(a.flush()).unwrap();
    assert!(matches!(s.status(), SpaceStatus::Faulted(r) if r.check == TamperCheck::DeviceSeq));
}

/// A transport whose realtime `recv()` is serialised behind an async mutex, as C-19.2's
/// `WsConnection` keeps its stream half: a second concurrent `recv()` waits for the first.
#[derive(Clone)]
struct LockedServer(FakeServer);

struct LockedRt {
    inner: crate::testing::fake::FakeRt,
    rx: futures::lock::Mutex<()>,
}

impl crate::host::Transport for LockedServer {
    async fn http(
        &self,
        req: crate::host::HttpRequest,
    ) -> Result<crate::host::HttpResponse, crate::host::TransportError> {
        crate::host::Transport::http(&self.0, req).await
    }

    type Realtime = LockedRt;

    async fn connect_realtime(&self, url: &str) -> Result<LockedRt, crate::host::TransportError> {
        Ok(LockedRt {
            inner: crate::host::Transport::connect_realtime(&self.0, url).await?,
            rx: futures::lock::Mutex::new(()),
        })
    }
}

impl crate::host::RealtimeConnection for LockedRt {
    async fn send(&self, frame: Vec<u8>) -> Result<(), crate::host::TransportError> {
        self.inner.send(frame).await
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, crate::host::TransportError> {
        let _g = self.rx.lock().await;
        self.inner.recv().await
    }

    async fn close(&self) {
        self.inner.close().await
    }
}

fn session_opens(srv: &FakeServer) -> usize {
    srv.state
        .borrow()
        .log
        .iter()
        .filter(|(m, p)| *m == crate::host::Method::Post && p == "/v1/sessions")
        .count()
}

/// C-7.4 / C-15.2 / C-2.3: the re-HELLO before session expiry runs on the open connection
/// through the loop's single `recv()` (no second concurrent receive, which deadlocks a
/// transport that serialises receivers); the loop keeps working across several re-HELLOs
/// without reconnecting, and `shutdown()` still ends `run()`.
#[test]
fn realtime_rehello_single_receiver() {
    let srv = server();
    srv.enable_realtime();
    srv.set_session_ms(600_000);
    let store = MemoryStore::new();
    let a = open(&srv, &store, "rhea@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let mut cfg = config("laptop");
    cfg.policy.use_realtime = true;
    let host = Host::new(LockedServer(srv.clone()), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("rhea@example.org"));
    let a = block_on(Sync::open(cfg, host)).unwrap();
    let sa = block_on(a.space_by_id(s.id())).unwrap();
    let run = a.run();
    let done = std::cell::Cell::new(false);
    let driver = async {
        for _ in 0..1000 {
            if a.status().realtime {
                break;
            }
            yield_now().await;
        }
        assert!(a.status().realtime);
        let opens = session_opens(&srv);
        let start = srv.clock.now.get();
        // Three session lifetimes of simulated time (the loop's sleeps advance the clock).
        for _ in 0..2_000_000 {
            if srv.clock.now.get() >= start + 1_800_000 {
                break;
            }
            yield_now().await;
        }
        assert!(srv.clock.now.get() >= start + 1_800_000, "the loop stalled");
        assert!(
            session_opens(&srv) >= opens + 2,
            "re-HELLO opened new sessions"
        );
        assert_eq!(srv.rt_connects(), 1, "no reconnect");
        assert!(a.status().realtime);
        // The loop still handles wake-ups after the re-HELLOs.
        let mut tx = sa.tx();
        tx.meta_set(NodeId([0; 16]), "after", MetaValue::Int(1));
        tx.commit().await.unwrap();
        for _ in 0..100_000 {
            if sa.info().await.map(|i| i.seq).unwrap_or(0) == 2 {
                break;
            }
            yield_now().await;
        }
        assert_eq!(sa.info().await.unwrap().seq, 2);
        a.shutdown();
        done.set(true);
    };
    let finished = block_on(async {
        let run = match select(run, Box::pin(driver)).await {
            Either::Left((r, _)) => return Some(r),
            Either::Right((_, run)) => run,
        };
        let bound = Box::pin(async {
            for _ in 0..100_000 {
                yield_now().await;
            }
        });
        match select(run, bound).await {
            Either::Left((r, _)) => Some(r),
            Either::Right(_) => None,
        }
    });
    assert!(done.get());
    finished.expect("run() returns after shutdown").unwrap();
}

/// C-7.2 / C-7.3: a client clock 2 h ahead of the server evaluates the refresh rule in
/// server time; it does not open a new session for every request.
#[test]
fn clock_ahead_reuses_session() {
    let srv = server();
    let ahead = TestClock::new(srv.clock.now.get() + 7_200_000);
    let a = open_with(
        &srv,
        &MemoryStore::new(),
        "abe@example.org",
        "laptop",
        ahead,
    );
    signed_up(&a);
    block_on(a.me()).unwrap();
    let before = session_opens(&srv);
    for _ in 0..5 {
        block_on(a.me()).unwrap();
    }
    assert_eq!(session_opens(&srv), before);
}

/// C-11.4 / C-18: `Sync::space(name)` picks "this account's root space in the namespace"
/// from the verified genesis, not from the server's listing labels. A server relabelling
/// a space of another namespace as this one's does not get it chosen.
#[test]
fn space_by_name_uses_verified_genesis() {
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "zed@example.org", "laptop");
    signed_up(&a);
    drop(a);
    let mut other = config("laptop");
    other.namespace = "org.other.app".into();
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("zed@example.org"));
    let a2 = block_on(Sync::open(other, host)).unwrap();
    let foreign = block_on(a2.create_space("music")).unwrap();
    block_on(a2.flush()).unwrap();
    drop(a2);
    let mut cfg = config("laptop");
    cfg.policy.follow = crate::config::Follow::All;
    let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("zed@example.org"));
    let a3 = block_on(Sync::open(cfg, host)).unwrap();
    srv.set_tamper(|req, resp| {
        let path = req.url.split('?').next().unwrap_or("");
        if req.method == crate::host::Method::Get && path.ends_with("/v1/spaces") {
            let mut v: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
            if let Some(items) = v["items"].as_array_mut() {
                for it in items {
                    it["namespace"] = serde_json::Value::from("org.example.app");
                }
            }
            resp.body = serde_json::to_vec(&v).unwrap();
        }
    });
    let s = block_on(a3.space("music")).unwrap();
    srv.clear_tamper();
    assert_ne!(s.id(), foreign.id(), "a relabelled space is not chosen");
    block_on(a3.flush()).unwrap();
    assert_eq!(block_on(a3.space("music")).unwrap().id(), s.id());
}

/// C-6.4 / C-17.1: a chain append the server acknowledges must be the entry at index `n`
/// of the re-read chain; a 200 while another entry sits at `n` is tamper
/// (`ServerResponse`), not success.
#[test]
fn acknowledged_chain_append_must_be_ours() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "yan@example.org", "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), "yan@example.org", "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
    // Another device appends first; A's pin is stale and A builds at the same index.
    let c = open(&srv, &MemoryStore::new(), "yan@example.org", "kiosk");
    let AccountStatus::Ready { account_id, .. } = a.account_status() else {
        panic!()
    };
    block_on(c.self_enroll(account_id)).unwrap();
    // The server claims success without committing A's entry.
    let path = format!("/v1/accounts/{}/chain", account_id.to_hex());
    srv.set_intercept(move |req| {
        (req.method == crate::host::Method::Post && req.url.ends_with(&path)).then(|| {
            crate::host::HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: format!(r#"{{"n":2,"hash":"{}"}}"#, "00".repeat(32)).into_bytes(),
            }
        })
    });
    let r = block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Own));
    assert!(
        matches!(&r, Err(Error::Tamper(t)) if t.check == TamperCheck::ServerResponse),
        "{r:?}"
    );
}

fn spaces_on_server(srv: &FakeServer) -> usize {
    srv.state.borrow().spaces_len()
}

/// C-17.1 / C-17.3 / C-18.5: a `POST /v1/spaces` whose outcome is unknown is resumed with
/// the same bytes and idempotency key; retrying through `space(name)` finds the created
/// space instead of creating a second one.
#[test]
fn space_create_outcome_unknown_resumes() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ada@example.org", "laptop");
    signed_up(&a);
    let once = std::rc::Rc::new(core::cell::Cell::new(true));
    let o = once.clone();
    srv.set_break_after(move |req| {
        let hit =
            req.method == crate::host::Method::Post && req.url.ends_with("/v1/spaces") && o.get();
        if hit {
            o.set(false);
        }
        hit
    });
    let r = block_on(a.space("music"));
    assert!(matches!(r, Err(Error::Offline)), "{r:?}");
    assert_eq!(spaces_on_server(&srv), 1, "the server committed it");
    let s = block_on(a.space("music")).unwrap();
    assert_eq!(spaces_on_server(&srv), 1, "no second space");
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 1);
    assert_eq!(block_on(a.space("music")).unwrap().id(), s.id());
}

/// GET /spaces still works, but every create response is lost. An unnamed
/// root on the server might be the still-pending home directory.
#[test]
fn named_space_repeated_lost_replies_keep_one_root() {
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "pat@example.org", "home");
    signed_up(&a);
    srv.set_break_after(|req| {
        req.method == crate::host::Method::Post && req.url.ends_with("/v1/spaces")
    });
    assert!(matches!(block_on(a.space("files")), Err(Error::Offline)));
    drop(a);
    let a = open(&srv, &store, "pat@example.org", "home");
    assert!(matches!(block_on(a.space("files")), Err(Error::Offline)));
    assert_eq!(spaces_on_server(&srv), 1);
    srv.set_break_after(|_| false);
    let s = block_on(a.space("files")).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(spaces_on_server(&srv), 1);
    assert_eq!(block_on(a.space("files")).unwrap().id(), s.id());
}

/// Two local callers can reach the same new name before either POST finishes.
#[test]
fn named_space_concurrent_first_lookup_creates_once() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "pat@example.org", "home");
    signed_up(&a);
    let (first, second) = block_on(async { futures::join!(a.space("files"), a.space("files")) });
    assert_eq!(first.unwrap().id(), second.unwrap().id());
    assert_eq!(spaces_on_server(&srv), 1);
}

/// C-18.5 / C-17.4: a definitive refusal of `POST /v1/spaces` removes the local record
/// (it is not left followed with nothing verified).
#[test]
fn space_create_refused_cleans_up() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "bea@example.org", "laptop");
    signed_up(&a);
    srv.set_intercept(|req| {
        (req.method == crate::host::Method::Post && req.url.ends_with("/v1/spaces"))
            .then(|| problem_resp(fsync_proto::ErrorCode::QuotaExceeded))
    });
    let r = block_on(a.create_space("x"));
    assert_eq!(
        r.err().and_then(|e| e.code().cloned()),
        Some(fsync_proto::ErrorCode::QuotaExceeded)
    );
    assert!(a.inner.spaces.borrow().is_empty());
    let rows = block_on(
        a.inner
            .db
            .scan(crate::store::table::SPACE, &[], None, usize::MAX),
    )
    .unwrap();
    assert!(rows.is_empty());
}

/// A transport whose matching requests wait while `closed` is set (a slow upload).
#[derive(Clone)]
struct GatedServer {
    srv: FakeServer,
    closed: std::rc::Rc<std::cell::Cell<bool>>,
    path: &'static str,
}

impl crate::host::Transport for GatedServer {
    async fn http(
        &self,
        req: crate::host::HttpRequest,
    ) -> Result<crate::host::HttpResponse, crate::host::TransportError> {
        if req.url.contains(self.path) {
            while self.closed.get() {
                yield_now().await;
            }
        }
        crate::host::Transport::http(&self.srv, req).await
    }

    type Realtime = crate::testing::fake::FakeRt;

    async fn connect_realtime(
        &self,
        url: &str,
    ) -> Result<crate::testing::fake::FakeRt, crate::host::TransportError> {
        crate::host::Transport::connect_realtime(&self.srv, url).await
    }
}

/// ROB-4 regression (C-15.2 step 4: PINGs and pushes are served on the connection; the
/// server closes one it hears nothing from for 90 s): in realtime mode the outbox flush runs
/// next to the receive path, so a push from another device is applied while this device's
/// upload is still in flight.
#[test]
fn realtime_serves_pushes_during_upload() {
    let srv = server();
    srv.enable_realtime();
    let store = MemoryStore::new();
    let a = open(&srv, &store, "rup@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let b = second_device(&srv, &a, "rup@example.org");
    let bs = block_on(b.space_by_id(s.id())).unwrap();
    let closed = std::rc::Rc::new(std::cell::Cell::new(false));
    let mut cfg = config("laptop");
    cfg.policy.use_realtime = true;
    let gated = GatedServer {
        srv: srv.clone(),
        closed: closed.clone(),
        path: "/reservations",
    };
    let host = Host::new(gated, store.clone(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("rup@example.org"));
    let a = block_on(Sync::open(cfg, host)).unwrap();
    let sa = block_on(a.space_by_id(s.id())).unwrap();
    let seq0 = block_on(sa.info()).unwrap().seq;
    let run = a.run();
    let applied_during_upload = std::cell::Cell::new(false);
    let driver = async {
        for _ in 0..1000 {
            if a.status().realtime {
                break;
            }
            yield_now().await;
        }
        assert!(a.status().realtime);
        // A's upload stalls at its reservation.
        closed.set(true);
        sa.put(
            "/big.bin",
            crate::PutSource::Bytes(crate::objects::tests::data(3, 300_000)),
            crate::PutOptions::default(),
        )
        .await
        .unwrap();
        for _ in 0..1000 {
            yield_now().await;
        }
        // B writes; the push reaches A while A's flush is still waiting.
        let mut tx = bs.tx();
        tx.meta_set(NodeId([0; 16]), "pushed", MetaValue::Bool(true));
        tx.commit().await.unwrap();
        b.flush().await.unwrap();
        for _ in 0..10_000 {
            if sa.info().await.map(|i| i.seq).unwrap_or(0) > seq0 {
                applied_during_upload.set(closed.get());
                break;
            }
            yield_now().await;
        }
        closed.set(false);
        a.shutdown();
    };
    block_on(async {
        match select(run, Box::pin(driver)).await {
            Either::Left((r, _)) => r,
            Either::Right((_, run)) => run.await,
        }
    })
    .unwrap();
    assert!(applied_during_upload.get());
}

/// ROB-3 regression (C-17.4: `rate_limited` → sleep Retry-After; `internal`/`unavailable`
/// → backoff; `seq_truncated` on a log read → bootstrap; C-15.2: polled spaces beyond the
/// subscription cap are handled as in C-15.4): a failed long poll is re-armed after a
/// delay instead of at once, and the delay lives in the poll future, not the loop.
#[test]
fn long_poll_errors_back_off() {
    use crate::retry::Backoff;
    use fsync_proto::{ErrorCode, Problem};
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "lpb@example.org", "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("x")).unwrap();
    block_on(a.flush()).unwrap();
    let c = a.inner.space_cell(&s.id()).unwrap();
    let mut b = Backoff::new();
    let mut red = std::collections::BTreeSet::new();
    let mut run = |r| {
        block_on(crate::sync_loop::after_poll(
            &a.inner, &c, r, &mut b, &mut red,
        ))
        .unwrap()
        .unwrap()
    };
    let mut limited = Problem::new(ErrorCode::RateLimited, "slow down");
    limited.retry_after = Some(7);
    assert_eq!(run(Err(crate::Error::server(limited))), 7_000);
    let d = run(Err(crate::Error::server(Problem::new(
        ErrorCode::Unavailable,
        "x",
    ))));
    assert!(d >= 250, "backoff, not an immediate re-poll: {d}");
    let d = run(Err(crate::Error::server(Problem::new(
        ErrorCode::Internal,
        "x",
    ))));
    assert!(d >= 500, "backoff grows: {d}");
    let d = run(Err(crate::Error::server(Problem::new(
        ErrorCode::NotMember,
        "x",
    ))));
    assert!(d > 0);
    assert!(run(Err(crate::Error::Offline)) > 0);
    // A good answer resets the backoff and re-polls at once.
    assert_eq!(run(Ok(Vec::new())), 0);
    let d = run(Err(crate::Error::server(Problem::new(
        ErrorCode::Unavailable,
        "x",
    ))));
    assert!(d < 500, "reset after success: {d}");
    // `seq_truncated` catches up (bootstraps) and re-polls at once.
    assert_eq!(
        run(Err(crate::Error::server(Problem::new(
            ErrorCode::SeqTruncated,
            "x"
        )))),
        0
    );
}

/// Recovery must not be held hostage to the expiration time of an abandoned pairing.
#[test]
fn cancel_pairing_then_recover() {
    let srv = server();
    let email = "cancel-pair@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "owner");
    let master = signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), email, "candidate");
    let req = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(b.cancel_enrollment()).unwrap();
    assert!(matches!(b.account_status(), AccountStatus::NoAccount));
    block_on(a.devices().decline(&req.enrollment_id)).unwrap();
    block_on(b.recover(&master)).unwrap();
    assert!(block_on(b.cancel_enrollment()).is_err());
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
}

/// Requests pass until the `last`-th, whose reply is lost. Everything after it fails.
fn cut_after(srv: &FakeServer, last: usize) -> std::rc::Rc<std::cell::Cell<usize>> {
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let (seen, reply) = (count.clone(), count.clone());
    srv.set_intercept(move |_| {
        seen.set(seen.get() + 1);
        (seen.get() > last).then(unavailable)
    });
    srv.set_break_after(move |_| reply.get() == last);
    count
}

fn unavailable() -> crate::host::HttpResponse {
    let p = fsync_proto::error::Problem::new(fsync_proto::ErrorCode::Unavailable, "down");
    crate::host::HttpResponse {
        status: 503,
        headers: Vec::new(),
        body: serde_json::to_vec(&p).unwrap(),
    }
}

fn reconnect(srv: &FakeServer) {
    srv.set_intercept(|_| None);
    srv.set_break_after(|_| false);
}

fn usable_with_one_own_key(owner: &Sync, b: &Sync) {
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
    let devices = block_on(owner.devices().list()).unwrap();
    assert_eq!(devices.len(), 2, "no leftover device");
    let chain = block_on(crate::account::onboard::own_chain(&owner.inner)).unwrap();
    assert_eq!(chain.keys().filter(|k| !k.primary).count(), 1);
    let s = block_on(b.create_space("notes")).unwrap();
    block_on(b.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 1);
}

/// C-18.3: a self-enrollment cut at any request continues with the same device, after a
/// restart and in the same process. An unfinished one is never reported as ready.
#[test]
fn self_enrollment_resumes_after_any_interruption() {
    let mut cuts = 0;
    for restart in [true, false] {
        for last in 0.. {
            let srv = server();
            let a = open(&srv, &MemoryStore::new(), "cut@example.org", "laptop");
            signed_up(&a);
            let account = a.inner.identity().unwrap().account_id();
            let store = MemoryStore::new();
            let mut b = open(&srv, &store, "cut@example.org", "kiosk");
            let count = cut_after(&srv, last);
            let result = block_on(b.self_enroll(account));
            reconnect(&srv);
            if result.is_ok() {
                assert!(
                    count.get() < last || last == 0,
                    "every request was cut once"
                );
                break;
            }
            cuts += 1;
            assert_eq!(b.account_status(), AccountStatus::NoAccount);
            if restart {
                b = open(&srv, &store, "cut@example.org", "kiosk");
                assert_eq!(b.account_status(), AccountStatus::NoAccount);
                assert!(!block_on(b.devices().removed()).unwrap());
            }
            block_on(b.self_enroll(account)).unwrap();
            usable_with_one_own_key(&a, &b);
        }
    }
    assert!(cuts > 10, "{cuts}");
}

/// The ID token covers `add-key` only directly after the self-enrollment. Another entry in
/// between must not prevent the device from finishing.
#[test]
fn self_enrollment_resumes_behind_another_entry() {
    let srv = server();
    let email = "between@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let account = a.inner.identity().unwrap().account_id();
    let store = MemoryStore::new();
    let b = open(&srv, &store, email, "kiosk");
    fail_add_key(&srv);
    assert!(block_on(b.self_enroll(account)).is_err());
    reconnect(&srv);
    drop(b);
    block_on(a.recovery().replace_master_key()).unwrap();
    let b = open(&srv, &store, email, "kiosk");
    let at = srv.state.borrow().log.len();
    block_on(b.self_enroll(account)).unwrap();
    // The real server refuses the ID token here.
    assert!(
        srv.state.borrow().log[at..]
            .iter()
            .any(|(_, p)| p == "/v1/sessions"),
    );
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
}

/// Fails every `add-key` before the server sees it.
fn fail_add_key(srv: &FakeServer) {
    srv.set_intercept(|req| {
        let entry = fsync_proto::from_slice::<fsync_proto::chain::ChainEntry>(&req.body).ok();
        entry
            .is_some_and(|e| matches!(e.body, fsync_proto::chain::ChainBody::AddKey(_)))
            .then(unavailable)
    });
}

/// An interrupted self-enrollment can also be given up, for pairing or for good.
#[test]
fn interrupted_self_enrollment_can_be_abandoned() {
    let srv = server();
    let email = "abandon@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let account = a.inner.identity().unwrap().account_id();
    let interrupted = |store: &MemoryStore| {
        let b = open(&srv, store, email, "tablet");
        fail_add_key(&srv);
        assert!(block_on(b.self_enroll(account)).is_err());
        reconnect(&srv);
        drop(b);
        open(&srv, store, email, "tablet")
    };
    let b = interrupted(&MemoryStore::new());
    block_on(b.cancel_enrollment()).unwrap();
    assert!(b.inner.identity().is_err());
    assert!(block_on(b.cancel_enrollment()).is_err());

    // Its device is in the chain already, so pairing needs a new one.
    let b = interrupted(&MemoryStore::new());
    let old = b.inner.identity().unwrap().device_id();
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    assert_ne!(b.inner.identity().unwrap().device_id(), old);
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Primary
        }
    );

    // A half-enrolled device that was removed is not brought back.
    let store = MemoryStore::new();
    let b = interrupted(&store);
    let old = b.inner.identity().unwrap().device_id();
    block_on(a.devices().revoke(old)).unwrap();
    block_on(b.self_enroll(account)).unwrap();
    assert_ne!(b.inner.identity().unwrap().device_id(), old);
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
}

/// C-18.2 steps 8 to 10: once approved, a device cut at any request stays pending until it
/// has its key, then finishes with one key.
#[test]
fn approval_with_own_key_resumes_after_any_interruption() {
    for last in 0.. {
        let srv = server();
        let email = "own-cut@example.org";
        let a = open(&srv, &MemoryStore::new(), email, "laptop");
        signed_up(&a);
        let store = MemoryStore::new();
        let b = open(&srv, &store, email, "tablet");
        let pe = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
        block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Own)).unwrap();
        let count = cut_after(&srv, last);
        // The app closes once a request fails.
        let cut = async {
            while count.get() <= last {
                yield_now().await;
            }
        };
        let done = match block_on(select(
            std::pin::pin!(b.await_enrollment()),
            std::pin::pin!(cut),
        )) {
            Either::Left((result, _)) => result.is_ok(),
            Either::Right(_) => false,
        };
        reconnect(&srv);
        if done {
            assert!(last > 6, "{last}");
            break;
        }
        drop(b);
        // Resume within the lifetime of the request, or long after it.
        if last % 2 == 0 {
            srv.clock.advance(16 * 60_000);
        }
        let b = open(&srv, &store, email, "tablet");
        assert!(matches!(
            b.account_status(),
            AccountStatus::PendingEnrollment { .. }
        ));
        assert_eq!(
            block_on(b.await_enrollment()).unwrap(),
            EnrollmentOutcome::Approved {
                key: KeyChoice::Own
            }
        );
        usable_with_one_own_key(&a, &b);
    }
}

/// C-18.2 steps 4 and 8 to 10: the wait survives any single failure, of the poll or after
/// the approval, whether the request was refused or its reply was lost.
fn wait_through_each_failure(key: KeyChoice, lost_reply: bool) {
    for nth in 1.. {
        let srv = server();
        let email = "blip@example.org";
        let a = open(&srv, &MemoryStore::new(), email, "laptop");
        signed_up(&a);
        let b = open(&srv, &MemoryStore::new(), email, "phone");
        let pe = block_on(b.request_enrollment(key)).unwrap();
        let approve = || async {
            let approved = a.devices().approve(&pe.enrollment_id, key).await;
            approved.unwrap();
        };
        // The first poll fails before the approval, all others after it.
        if nth > 1 {
            block_on(approve());
        }
        let seen = std::rc::Rc::new(std::cell::Cell::new(0));
        let (before, after) = (seen.clone(), seen.clone());
        srv.set_intercept(move |_| {
            before.set(before.get() + 1);
            (!lost_reply && before.get() == nth).then(unavailable)
        });
        srv.set_break_after(move |_| lost_reply && after.get() == nth);
        let ended = std::cell::Cell::new(false);
        let wait = async {
            let outcome = b.await_enrollment().await;
            ended.set(true);
            (outcome, seen.get())
        };
        let (outcome, used) = if nth > 1 {
            block_on(wait)
        } else {
            let late = async {
                // A wait that gives up sends no second poll.
                while seen.get() < 2 && !ended.get() {
                    yield_now().await;
                }
                approve().await;
            };
            block_on(futures::future::join(wait, late)).0
        };
        reconnect(&srv);
        assert_eq!(outcome.unwrap(), EnrollmentOutcome::Approved { key });
        if key == KeyChoice::Own {
            usable_with_one_own_key(&a, &b);
        }
        assert_eq!(
            block_on(b.holds_primary_key()).unwrap(),
            key == KeyChoice::Primary
        );
        if used < nth {
            assert!(nth > 4, "{nth}");
            break;
        }
    }
}

#[test]
fn approval_wait_survives_a_refused_request_with_own_key() {
    wait_through_each_failure(KeyChoice::Own, false);
}

#[test]
fn approval_wait_survives_a_refused_request_with_primary_key() {
    wait_through_each_failure(KeyChoice::Primary, false);
}

#[test]
fn approval_wait_survives_a_lost_reply_with_own_key() {
    wait_through_each_failure(KeyChoice::Own, true);
}

#[test]
fn approval_wait_survives_a_lost_reply_with_primary_key() {
    wait_through_each_failure(KeyChoice::Primary, true);
}

/// An outage that outlasts the request ends the wait with its error. The request is kept,
/// so calling again finds the approval. A refusal ends it at once.
#[test]
fn approval_wait_is_bounded_and_strict() {
    let srv = server();
    let email = "outage@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), email, "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    let polls = std::rc::Rc::new(std::cell::Cell::new(0));
    let fail = |code: fsync_proto::ErrorCode, retry_after| {
        let (polls, code) = (polls.clone(), code.clone());
        polls.set(0);
        srv.set_intercept(move |_| {
            polls.set(polls.get() + 1);
            let mut p = fsync_proto::error::Problem::new(code.clone(), "no");
            p.retry_after = retry_after;
            Some(crate::host::HttpResponse {
                status: p.status,
                headers: Vec::new(),
                body: serde_json::to_vec(&p).unwrap(),
            })
        });
    };
    use fsync_proto::ErrorCode;
    for (code, retry_after, most) in [
        (ErrorCode::Unavailable, None, 451),
        (ErrorCode::Internal, None, 451),
        // Asks for less load, but never stalls the wait for long.
        (ErrorCode::RateLimited, Some(10), 91),
        (ErrorCode::RateLimited, Some(86_400), 16),
    ] {
        let start = srv.clock.now.get();
        fail(code.clone(), retry_after);
        let e = block_on(b.await_enrollment()).unwrap_err();
        assert_eq!(e.code(), Some(&code));
        assert_eq!(srv.clock.now.get() - start, 15 * 60_000);
        assert_eq!(polls.get(), most);
    }
    fail(ErrorCode::Unauthorized, None);
    let e = block_on(b.await_enrollment()).unwrap_err();
    assert_eq!(e.code(), Some(&ErrorCode::Unauthorized));
    assert_eq!(polls.get(), 1);
    assert!(matches!(
        b.account_status(),
        AccountStatus::PendingEnrollment { .. }
    ));
    reconnect(&srv);
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Primary
        }
    );
}

/// Two tabs of one app share the engine: both show the same request and both learn the
/// actual outcome. A cancelled request ends every wait, also during an outage.
#[test]
fn concurrent_approval_waits_share_the_outcome() {
    for key in [KeyChoice::Own, KeyChoice::Primary] {
        let srv = server();
        let email = "tabs@example.org";
        let a = open(&srv, &MemoryStore::new(), email, "laptop");
        signed_up(&a);
        let b = open(&srv, &MemoryStore::new(), email, "browser");
        let (first, second) = block_on(futures::future::join(
            b.request_enrollment(KeyChoice::Primary),
            b.request_enrollment(KeyChoice::Primary),
        ));
        let pe = first.unwrap();
        assert_eq!(pe, second.unwrap());
        assert_eq!(block_on(a.devices().pending()).unwrap().len(), 1);
        let approve = async {
            for _ in 0..8 {
                yield_now().await;
            }
            a.devices().approve(&pe.enrollment_id, key).await.unwrap();
        };
        let (first, second, ()) = block_on(futures::future::join3(
            b.await_enrollment(),
            b.await_enrollment(),
            approve,
        ));
        assert_eq!(first.unwrap(), EnrollmentOutcome::Approved { key });
        assert_eq!(second.unwrap(), EnrollmentOutcome::Approved { key });
        assert_eq!(block_on(a.devices().list()).unwrap().len(), 2);
    }

    let srv = server();
    let email = "tabs-end@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let b = open(&srv, &MemoryStore::new(), email, "browser");
    let old = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    srv.set_intercept(|_| Some(unavailable()));
    let cancel = async {
        for _ in 0..8 {
            yield_now().await;
        }
        b.cancel_enrollment().await.unwrap();
    };
    let (first, second, ()) = block_on(futures::future::join3(
        b.await_enrollment(),
        b.await_enrollment(),
        cancel,
    ));
    assert_eq!(first.unwrap(), EnrollmentOutcome::Declined);
    assert_eq!(second.unwrap(), EnrollmentOutcome::Declined);
    reconnect(&srv);
    assert_eq!(b.account_status(), AccountStatus::NoAccount);

    // Only an open request for the same key is reused.
    let new = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    assert_ne!(new.enrollment_id, old.enrollment_id);
    let own = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
    assert_ne!(own.enrollment_id, new.enrollment_id);
    block_on(a.devices().decline(&own.enrollment_id)).unwrap();
    let next = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
    assert_ne!(next.enrollment_id, own.enrollment_id);
    srv.clock.advance(16 * 60_000);
    let last = block_on(b.request_enrollment(KeyChoice::Own)).unwrap();
    assert_ne!(last.enrollment_id, next.enrollment_id);
}

/// C-3.1: a cached discovery document outlives a failing server, but not one that no
/// longer speaks this protocol. The removal check stays separate and strict.
#[test]
fn stale_discovery_survives_only_temporary_errors() {
    let srv = server();
    let email = "stale@example.org";
    let store = MemoryStore::new();
    let a = open(&srv, &store, email, "laptop");
    signed_up(&a);
    let s = block_on(a.space("files")).unwrap();
    let mut tx = s.tx();
    tx.meta_set(NodeId([0; 16]), "by", MetaValue::Text("me".into()));
    block_on(tx.commit()).unwrap();
    let account = a.account_status();
    drop((a, s));
    srv.clock.advance(25 * 3_600_000);
    let reopen = || {
        let host = Host::new(srv.clone(), store.clone(), srv.clock.clone())
            .with_id_tokens(TestIdTokens::new(email));
        block_on(Sync::open(config("laptop"), host))
    };
    use fsync_proto::ErrorCode;
    for (code, temporary) in [
        (ErrorCode::Internal, true),
        (ErrorCode::Unavailable, true),
        (ErrorCode::RateLimited, true),
        (ErrorCode::Unauthorized, false),
        (ErrorCode::NotFound, false),
    ] {
        let served = code.clone();
        srv.set_intercept(move |_| {
            let p = fsync_proto::error::Problem::new(served.clone(), "no");
            Some(crate::host::HttpResponse {
                status: p.status,
                headers: Vec::new(),
                body: serde_json::to_vec(&p).unwrap(),
            })
        });
        let opened = reopen();
        assert_eq!(opened.is_ok(), temporary, "{code:?}");
        let Ok(a) = opened else { continue };
        assert_eq!(a.account_status(), account);
        let e = block_on(a.devices().removed()).unwrap_err();
        assert!(e.is_temporary(), "{e:?}");
        // Local content and the unsent change stay available.
        let s = block_on(a.space("files")).unwrap();
        assert!(!block_on(s.pending()).unwrap().is_empty());
    }
    srv.set_intercept(|_| {
        Some(crate::host::HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: b"<html>".to_vec(),
        })
    });
    assert!(matches!(reopen(), Err(Error::Protocol(_))));
    reconnect(&srv);
    let a = reopen().unwrap();
    assert!(!block_on(a.devices().removed()).unwrap());
    block_on(a.flush()).unwrap();
}

/// An approval counts even if the device returns after the request expired. Only the
/// signed chain can say that it was not approved.
#[test]
fn late_return_finds_the_approval() {
    let srv = server();
    let email = "late@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let store = MemoryStore::new();
    let b = open(&srv, &store, email, "phone");
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    drop(b);
    srv.clock.advance(16 * 60_000);
    let b = open(&srv, &store, email, "phone");
    // The chain cannot be read: the outcome is unknown and nothing is discarded.
    srv.set_intercept(|req| req.url.contains("/chain").then(unavailable));
    assert!(block_on(b.await_enrollment()).is_err());
    reconnect(&srv);
    drop(b);
    let b = open(&srv, &store, email, "phone");
    assert_eq!(
        block_on(b.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Primary
        }
    );
    assert!(matches!(b.account_status(), AccountStatus::Ready { .. }));
    assert_eq!(block_on(a.devices().list()).unwrap().len(), 2);

    // Without an approval it expires as before.
    let c = open(&srv, &MemoryStore::new(), email, "other");
    block_on(c.request_enrollment(KeyChoice::Primary)).unwrap();
    srv.clock.advance(16 * 60_000);
    assert_eq!(
        block_on(c.await_enrollment()).unwrap(),
        EnrollmentOutcome::Expired
    );
    assert_eq!(c.account_status(), AccountStatus::NoAccount);
}

/// The server decides when a request expires. A local clock running ahead does not.
#[test]
fn fast_clock_does_not_expire_a_request() {
    let srv = server();
    let email = "fast@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    let clock = TestClock::new(srv.clock.now.get() + 3_600_000);
    let b = open_with(&srv, &MemoryStore::new(), email, "phone", clock);
    let pe = block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    let approve = async {
        // Let the new device ask at least once while it is still pending.
        for _ in 0..8 {
            yield_now().await;
        }
        a.devices()
            .approve(&pe.enrollment_id, KeyChoice::Primary)
            .await
            .unwrap();
    };
    let (outcome, ()) = block_on(futures::future::join(b.await_enrollment(), approve));
    assert_eq!(
        outcome.unwrap(),
        EnrollmentOutcome::Approved {
            key: KeyChoice::Primary
        }
    );
}

fn confirm(sync: &Sync) -> String {
    let c = sync.master_key_ceremony().unwrap();
    let groups = master_groups(&c.text);
    let answers: Vec<_> = c
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].to_string()))
        .collect();
    block_on(sync.confirm_master_key(&answers)).unwrap();
    c.text.clone()
}

fn recovers(srv: &FakeServer, email: &str, key: &str) -> bool {
    block_on(open(srv, &MemoryStore::new(), email, "rescue").recover(key)).is_ok()
}

/// C-3.4: a replacement cut at any request leaves a key that recovers the account. Either
/// the old one still does, or the next sync shows the ceremony of the new one.
#[test]
fn master_key_replacement_resumes_after_any_interruption() {
    let (mut kept, mut resumed) = (0, 0);
    for last in 0.. {
        let srv = server();
        let email = "replace-cut@example.org";
        let store = MemoryStore::new();
        let a = open(&srv, &store, email, "laptop");
        let old = signed_up(&a);
        cut_after(&srv, last);
        let result = block_on(a.recovery().replace_master_key());
        reconnect(&srv);
        if result.is_ok() {
            break;
        }
        assert!(matches!(a.account_status(), AccountStatus::Ready { .. }));
        assert!(a.master_key_ceremony().is_none());
        drop(a);
        let a = open(&srv, &store, email, "laptop");
        block_on(a.flush()).unwrap();
        if matches!(a.account_status(), AccountStatus::Ready { .. }) {
            kept += 1;
            assert!(recovers(&srv, email, &old));
            continue;
        }
        resumed += 1;
        drop(a);
        let a = open(&srv, &store, email, "laptop");
        let new = confirm(&a);
        assert_ne!(new, old);
        assert!(matches!(a.account_status(), AccountStatus::Ready { .. }));
        assert!(!recovers(&srv, email, &old));
        assert!(recovers(&srv, email, &new));
        // Nothing is left to resume.
        block_on(a.flush()).unwrap();
        assert!(matches!(a.account_status(), AccountStatus::Ready { .. }));
    }
    assert!(kept > 0 && resumed > 3, "{kept} {resumed}");
}

/// Calling it again after a failure continues with the same key.
#[test]
fn master_key_replacement_retry_uses_the_same_key() {
    let srv = server();
    let email = "replace-retry@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    signed_up(&a);
    srv.set_intercept(|req| req.url.ends_with("/master-blob").then(unavailable));
    assert!(block_on(a.recovery().replace_master_key()).is_err());
    reconnect(&srv);
    let entries = block_on(crate::account::onboard::own_chain(&a.inner))
        .unwrap()
        .len();
    let c = block_on(a.recovery().replace_master_key()).unwrap();
    let chain = block_on(crate::account::onboard::own_chain(&a.inner)).unwrap();
    assert_eq!(chain.len(), entries);
    assert!(recovers(&srv, email, &c.text));
}

/// A replacement that was overtaken by one on another device is dropped. The key the
/// person saved there stays valid.
#[test]
fn superseded_master_key_replacement_is_dropped() {
    let srv = server();
    let email = "superseded@example.org";
    let store = MemoryStore::new();
    let a = open(&srv, &store, email, "laptop");
    signed_up(&a);
    let b = second_device(&srv, &a, email);
    srv.set_intercept(|req| req.url.ends_with("/master-blob").then(unavailable));
    assert!(block_on(a.recovery().replace_master_key()).is_err());
    reconnect(&srv);
    let current = block_on(b.recovery().replace_master_key()).unwrap();
    for _ in 0..2 {
        block_on(a.flush()).unwrap();
        assert!(matches!(a.account_status(), AccountStatus::Ready { .. }));
        assert!(recovers(&srv, email, &current.text));
    }
}

/// C-18.4 step 7: completing a recovery cut at any request finishes after a restart. Once
/// the removal has begun, the device goes and a new master key is issued. The account is
/// recoverable in every state.
#[test]
fn recovery_completion_resumes_after_any_interruption() {
    let (mut untouched, mut resumed) = (0, 0);
    for last in 0.. {
        let srv = server();
        let email = "complete-cut@example.org";
        let a = open(&srv, &MemoryStore::new(), email, "lost");
        let old = signed_up(&a);
        block_on(a.create_space("files")).unwrap();
        block_on(a.flush()).unwrap();
        let store = MemoryStore::new();
        let r = open(&srv, &store, email, "new");
        let rec = block_on(r.recover(&old)).unwrap();
        block_on(r.flush()).unwrap();
        cut_after(&srv, last);
        let result = block_on(rec.complete(&r, Vec::new()));
        reconnect(&srv);
        if result.is_ok() {
            break;
        }
        drop(r);
        let r = open(&srv, &store, email, "new");
        for _ in 0..2 {
            block_on(r.flush()).unwrap();
        }
        let devices = block_on(r.devices().list()).unwrap().len();
        if matches!(r.account_status(), AccountStatus::Ready { .. }) {
            untouched += 1;
            assert_eq!(devices, 2, "cut {last}");
            assert!(recovers(&srv, email, &old));
            continue;
        }
        resumed += 1;
        assert_eq!(devices, 1, "cut {last}");
        let new = confirm(&r);
        block_on(r.flush()).unwrap();
        assert!(!block_on(r.devices().revocation_pending()).unwrap());
        assert!(!recovers(&srv, email, &old));
        assert!(recovers(&srv, email, &new), "cut {last}");
        assert!(block_on(r.space("files")).is_ok());
    }
    assert!(untouched > 0 && resumed > 10, "{untouched} {resumed}");
}

/// A refused completion owes neither a removal nor a new master key.
#[test]
fn refused_recovery_completion_keeps_the_master_key() {
    let srv = server();
    let email = "complete-refused@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "laptop");
    let old = signed_up(&a);
    let r = open(&srv, &MemoryStore::new(), email, "new");
    let rec = block_on(r.recover(&old)).unwrap();
    let me = r.inner.identity().unwrap().device_id();
    assert!(block_on(rec.complete(&r, vec![me])).is_err());
    block_on(r.flush()).unwrap();
    assert!(matches!(r.account_status(), AccountStatus::Ready { .. }));
    assert!(recovers(&srv, email, &old));
}

fn pairing(srv: &FakeServer, store: &MemoryStore, email: &str) -> Sync {
    let b = open(srv, store, email, "candidate");
    block_on(b.request_enrollment(KeyChoice::Primary)).unwrap();
    b
}

/// Nothing that ends a pairing reaches an account the device got another way.
fn pairing_is_over(b: &Sync) {
    let before = (b.account_status(), b.inner.identity().unwrap().device_id());
    assert!(matches!(
        block_on(b.cancel_enrollment()),
        Err(Error::InvalidArgument(_))
    ));
    assert_eq!(block_on(b.withdraw_enrollment()).unwrap(), None);
    assert!(block_on(b.await_enrollment()).is_err());
    let after = (b.account_status(), b.inner.identity().unwrap().device_id());
    assert_eq!(after, before);
}

/// C-18.1, C-18.2: a person without an account asked for approval first and then signed up.
/// Cancelling late used to delete the only device of the new account.
#[test]
fn sign_up_replaces_a_pending_enrollment() {
    let srv = server();
    let store = MemoryStore::new();
    let b = pairing(&srv, &store, "first@example.org");
    assert!(matches!(
        block_on(b.sign_up()).unwrap(),
        SignUpOutcome::Created { .. }
    ));
    pairing_is_over(&b);
    confirm(&b);
    pairing_is_over(&b);
    drop(b);
    let b = open(&srv, &store, "first@example.org", "candidate");
    pairing_is_over(&b);
    let s = block_on(b.create_space("notes")).unwrap();
    block_on(b.flush()).unwrap();
    assert_eq!(block_on(s.info()).unwrap().seq, 1);
}

/// C-18.4: the same for recovery. A wrong key leaves the request alone, and a waiting
/// `await_enrollment` ends.
#[test]
fn recovery_replaces_a_pending_enrollment() {
    let srv = server();
    let email = "rescue@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "owner");
    let master = signed_up(&a);
    let other = signed_up(&open(&srv, &MemoryStore::new(), "x@example.org", "x"));
    let store = MemoryStore::new();
    let b = pairing(&srv, &store, email);
    assert!(block_on(b.recover(&other)).is_err());
    assert!(matches!(
        b.account_status(),
        AccountStatus::PendingEnrollment { .. }
    ));
    let recover = async {
        for _ in 0..8 {
            yield_now().await;
        }
        b.recover(&master).await
    };
    let (waited, recovered) = block_on(futures::future::join(b.await_enrollment(), recover));
    recovered.unwrap();
    assert_eq!(waited.unwrap(), EnrollmentOutcome::Declined);
    pairing_is_over(&b);
    // Another recovery would replace the keys of a working device.
    let device = b.inner.identity().unwrap().device_id();
    assert!(matches!(
        block_on(b.recover(&master)),
        Err(Error::InvalidArgument(_))
    ));
    drop(b);
    let b = open(&srv, &store, email, "candidate");
    assert_eq!(b.inner.identity().unwrap().device_id(), device);
    pairing_is_over(&b);
    assert_eq!(block_on(a.devices().list()).unwrap().len(), 2);
}

/// A recovery cut at any request never mixes the old request with the new keys, in the same
/// process or after a restart, and can be repeated or cancelled.
#[test]
fn interrupted_recovery_leaves_no_pending_enrollment() {
    let mut cuts = 0;
    for restart in [true, false] {
        for last in 0.. {
            let srv = server();
            let email = "rescue-cut@example.org";
            let a = open(&srv, &MemoryStore::new(), email, "owner");
            let master = signed_up(&a);
            let store = MemoryStore::new();
            let mut b = pairing(&srv, &store, email);
            cut_after(&srv, last);
            let result = block_on(b.recover(&master));
            reconnect(&srv);
            if result.is_ok() {
                break;
            }
            if restart {
                drop(b);
                b = open(&srv, &store, email, "candidate");
            }
            match b.account_status() {
                // Nothing was sent yet, so the request can still be approved.
                AccountStatus::PendingEnrollment { .. } => {
                    block_on(b.recover(&master)).unwrap();
                }
                AccountStatus::NoAccount => {
                    cuts += 1;
                    assert!(block_on(b.await_enrollment()).is_err());
                    if last % 2 == 0 {
                        block_on(b.cancel_enrollment()).unwrap();
                    }
                    block_on(b.recover(&master)).unwrap();
                }
                AccountStatus::Ready { .. } => cuts += 1,
                x => panic!("{x:?}"),
            }
            pairing_is_over(&b);
            assert!(block_on(b.holds_primary_key()).unwrap());
        }
    }
    assert!(cuts > 3, "{cuts}");
}

/// Older versions kept the request in the store of a recovered device, where it would still
/// arm `cancel_enrollment`.
#[test]
fn stored_request_of_a_recovered_device_is_ignored() {
    use crate::store::{meta_key, table};
    let srv = server();
    let email = "stale-request@example.org";
    let a = open(&srv, &MemoryStore::new(), email, "owner");
    let master = signed_up(&a);
    let store = MemoryStore::new();
    let b = pairing(&srv, &store, email);
    let row = block_on(b.inner.db.get(table::META, meta_key::ENROLLMENT)).unwrap();
    block_on(b.recover(&master)).unwrap();
    let mut old = crate::host::WriteBatch::default();
    old.put(table::META, meta_key::ENROLLMENT, row.unwrap());
    block_on(b.inner.db.commit(old)).unwrap();
    drop(b);
    let b = open(&srv, &store, email, "candidate");
    pairing_is_over(&b);
}
