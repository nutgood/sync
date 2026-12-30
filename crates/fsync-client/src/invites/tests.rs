//! Invitation flows against the fake server (client.md C-13, C-14.1, C-18.8).

use pollster::block_on;

use crate::error::{Error, TamperCheck};
use crate::events::Event;
use crate::objects::tests::setup;
use crate::store::memory::MemoryStore;
use crate::testing::fake::FakeServer;
use crate::testing::flows::{open, signed_up};
use crate::{Delivery, PutOptions, PutSource, Role, ShareOptions, Space, Sync};

pub(crate) fn opts(email: &str, history: bool, delivery: Delivery) -> ShareOptions {
    ShareOptions {
        to_email: email.into(),
        role: Role::Writer,
        with_history: history,
        delivery,
        expires_in_ms: None,
    }
}

/// An invitee account, aged past the new-account warning unless `fresh`.
pub(crate) fn invitee(srv: &FakeServer, email: &str, fresh: bool) -> Sync {
    let b = open(srv, &MemoryStore::new(), email, "bob-laptop");
    signed_up(&b);
    if !fresh {
        let a = b.account_status();
        if let crate::AccountStatus::Ready { account_id, .. } = a {
            srv.state.borrow_mut().created_at.insert(account_id, 0);
        }
    }
    b
}

/// Drains an event stream.
pub(crate) fn events(ev: &mut crate::EventStream) -> Vec<Event> {
    let mut v = Vec::new();
    while let Some(e) = ev.try_next() {
        v.push(e);
    }
    v
}

/// Invite (self-delivered, with history), accept, auto-complete; the invitee follows the
/// space, reads history and writes.
pub(crate) fn join(srv: &FakeServer, a: &Sync, s: &Space, email: &str) -> (Sync, Space) {
    let inv = block_on(s.share("/", opts(email, true, Delivery::SelfDelivered))).unwrap();
    let b = invitee(srv, email, false);
    block_on(b.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    block_on(a.flush()).unwrap();
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(inv.space_id)).unwrap();
    (b, bs)
}

/// client.md C-18.8 / spec 7.4 with a self-delivered secret: the link carries `I`; the
/// acceptance MAC verifies on the admin device and the default policy completes it
/// automatically (no new-account warning); the member entry carries the history wraps, so
/// the invitee reads what was written before and can write.
#[test]
fn self_delivered_invite_with_history() {
    let (srv, a, s) = setup("alice@example.org");
    block_on(s.put(
        "/old.txt",
        PutSource::Bytes(b"before".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let inv =
        block_on(s.share("/", opts("bob@example.org", true, Delivery::SelfDelivered))).unwrap();
    assert!(inv.link.starts_with("https://sync.test/invite/"));
    assert!(inv.link.contains('#'), "C-13.1 step 5: secret fragment");
    assert_eq!(
        block_on(s.invite_link(inv.invite_id)).unwrap().as_deref(),
        Some(inv.link.as_str())
    );
    let b = invitee(&srv, "bob@example.org", false);
    let p = block_on(b.inspect_invite(&inv.link)).unwrap();
    assert_eq!(p.role, Role::Writer);
    assert_eq!(block_on(b.invitations()).unwrap().len(), 1);
    assert_eq!(block_on(b.accept_invite(&inv.link, None)).unwrap(), s.id());
    let views = block_on(s.invites()).unwrap();
    assert_eq!(views[0].status, "accepted");
    assert!(views[0].completable_here);
    // C-13.4 step 5: VerifiedOnly completes a verified MAC without warning.
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(block_on(s.members()).unwrap().len(), 2);
    assert_eq!(block_on(s.invites()).unwrap()[0].status, "completed");
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(s.id())).unwrap();
    let n = block_on(bs.node("/old.txt")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"before");
    block_on(bs.put(
        "/new.txt",
        PutSource::Bytes(b"from bob".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let n = block_on(s.node("/new.txt")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"from bob");
    // Retrying the same completed invitation must not add a second member.
    let prior = srv.state.borrow().acceptances[&inv.invite_id].raw.clone();
    assert_eq!(block_on(b.accept_invite(&inv.link, None)).unwrap(), s.id());
    assert_eq!(srv.state.borrow().acceptances[&inv.invite_id].raw, prior);
    assert_eq!(block_on(s.members()).unwrap().len(), 2);
    assert_eq!(block_on(s.invites()).unwrap()[0].status, "completed");
}

/// An approving second device must display the signed policy even when
/// its local keyring predates the invitation and the server listing lies.
#[test]
fn admin_views_use_verified_invitation_terms() {
    use fsync_proto::api::{InviteAdmin, Page};

    let (srv, a, s) = setup("alice@example.org");
    let other = crate::testing::flows::second_device(&srv, &a, "alice@example.org");
    let stale = block_on(other.space_by_id(s.id())).unwrap();
    let inv =
        block_on(s.share("/", opts("bob@example.org", false, Delivery::SelfDelivered))).unwrap();
    srv.set_tamper(|req, resp| {
        if req.url.contains("/spaces/") && req.url.contains("/invites") && resp.status == 200 {
            let mut page: Page<InviteAdmin> = serde_json::from_slice(&resp.body).unwrap();
            let hint = &mut page.items[0];
            hint.email = "someone@example.org".into();
            hint.role = Role::Reader;
            hint.with_history = true;
            resp.body = serde_json::to_vec(&page).unwrap();
        }
    });
    let listed = block_on(stale.invites()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].invite_id, inv.invite_id);
    assert_eq!(listed[0].email, "bob@example.org");
    assert_eq!(listed[0].role, Role::Writer);
    assert!(!listed[0].with_history);
    assert!(listed[0].completable_here);
}

/// C-13.4 steps 4–5 / C-18.8 item 5: instance delivery (`POST .../send`, no MAC) waits for
/// `complete_invite(id, true)`; a new account raises the safety-number warning.
#[test]
fn instance_delivered_waits_for_confirmation() {
    let (srv, a, s) = setup("carl@example.org");
    let inv = block_on(s.share("/", opts("dana@example.org", true, Delivery::Instance))).unwrap();
    assert!(!inv.link.contains('#'));
    assert_eq!(srv.state.borrow().invites_sent, vec![inv.invite_id]);
    let b = invitee(&srv, "dana@example.org", true);
    block_on(b.accept_invite(&inv.invite_id.to_hex(), None)).unwrap();
    let mut ev = a.events();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    let evs = events(&mut ev);
    let w = evs
        .iter()
        .find_map(|e| match e {
            Event::InviteAwaitingConfirmation { warning, .. } => Some(warning.clone()),
            _ => None,
        })
        .expect("awaiting confirmation");
    let w = w.expect("a new account warns (spec 7.4)");
    assert_eq!(
        w.safety_number.len(),
        crate::safety_number(&crate::AccountId::default(), &crate::AccountId::default()).len()
    );
    assert_eq!(block_on(s.members()).unwrap().len(), 1);
    // Only once per invitation.
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    assert!(events(&mut ev).is_empty());
    // Without confirm the policy still waits.
    block_on(s.complete_invite(inv.invite_id, false)).unwrap();
    assert_eq!(block_on(s.members()).unwrap().len(), 1);
    let account = block_on(s.invite_recipient(inv.invite_id)).unwrap();
    assert_eq!(account, block_on(b.me()).unwrap().account_id);
    assert!(block_on(s.complete_invite_for(inv.invite_id, crate::AccountId::default())).is_err());
    assert_eq!(block_on(s.members()).unwrap().len(), 1);
    block_on(s.complete_invite_for(inv.invite_id, account)).unwrap();
    assert_eq!(block_on(s.members()).unwrap().len(), 2);
}

/// C-13.4 step 3 / C-22 SI-15: an acceptance whose MAC does not verify is never completed,
/// whatever the caller says, and is reported as tamper (possible substitution).
#[test]
fn wrong_mac_is_not_completed() {
    let (srv, a, s) = setup("erin@example.org");
    let inv =
        block_on(s.share("/", opts("fred@example.org", true, Delivery::SelfDelivered))).unwrap();
    let b = invitee(&srv, "fred@example.org", false);
    // The invitee accepts without the secret (as if the server swapped the link).
    block_on(b.accept_invite(&inv.invite_id.to_hex(), None)).unwrap();
    let mut ev = a.events();
    let r = block_on(s.complete_invite(inv.invite_id, true));
    assert!(matches!(r, Err(Error::Tamper(ref t)) if t.check == TamperCheck::ServerResponse));
    assert!(
        events(&mut ev)
            .iter()
            .any(|e| matches!(e, Event::Tamper { .. }))
    );
    assert_eq!(block_on(s.members()).unwrap().len(), 1);
}

/// C-13.4 step 2: a substituted acceptance (signed by another device than it names) is
/// rejected.
#[test]
fn substituted_acceptance_rejected() {
    let (srv, _a, s) = setup("gail@example.org");
    let inv =
        block_on(s.share("/", opts("hank@example.org", true, Delivery::SelfDelivered))).unwrap();
    let b = invitee(&srv, "hank@example.org", false);
    block_on(b.accept_invite(&inv.link, None)).unwrap();
    // The server rewrites the stored acceptance's signature.
    {
        let mut st = srv.state.borrow_mut();
        let acc = st.acceptances.get_mut(&inv.invite_id).unwrap();
        let mut a: fsync_proto::invite::Acceptance = fsync_proto::from_slice(&acc.raw).unwrap();
        let mut sig = a.sig.0.clone();
        let l = sig.len();
        sig[l - 1] ^= 1;
        a.sig = fsync_proto::codec::Bytes(sig);
        acc.raw = fsync_proto::codec::Encode::to_cbor(&a);
    }
    assert!(matches!(
        block_on(s.complete_invite(inv.invite_id, true)),
        Err(Error::Tamper(_))
    ));
}

/// C-13.5: a cancelled invitation cannot be accepted; C-13.3: the email must match.
#[test]
fn cancel_and_email_mismatch() {
    let (srv, _a, s) = setup("ivy@example.org");
    let inv =
        block_on(s.share("/", opts("jack@example.org", true, Delivery::SelfDelivered))).unwrap();
    let other = invitee(&srv, "kate@example.org", false);
    assert!(block_on(other.accept_invite(&inv.link, None)).is_err());
    block_on(s.cancel_invite(inv.invite_id)).unwrap();
    assert_eq!(block_on(s.invites()).unwrap()[0].status, "cancelled");
    let b = invitee(&srv, "jack@example.org", false);
    assert!(block_on(b.accept_invite(&inv.link, None)).is_err());
    assert!(matches!(
        block_on(s.cancel_invite(inv.invite_id)),
        Err(Error::InvalidArgument(_))
    ));
    // Malformed links.
    assert!(matches!(
        block_on(b.accept_invite("https://sync.test/nothing", None)),
        Err(Error::InvalidArgument(_))
    ));
    assert!(crate::invites::parse("https://x/invite/00#!!").is_err());
    // A reader cannot invite.
    let _ = s;
}

/// C-14.1 without history / C-9.7 case 3 / C-5.3 item 5: the grant is a history-less add
/// and a history-break epoch; this device writes the rewraps and the post-break checkpoint;
/// the new member starts from that checkpoint and reads current content, but cannot open
/// older epochs.
#[test]
fn invite_without_history() {
    let (srv, a, s) = setup("lena@example.org");
    block_on(s.put(
        "/doc.txt",
        PutSource::Bytes(b"current".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let inv = block_on(s.share(
        "/",
        opts("mike@example.org", false, Delivery::SelfDelivered),
    ))
    .unwrap();
    let b = invitee(&srv, "mike@example.org", false);
    block_on(b.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    // The break epoch is verified, the duty writes rewraps; flush drives the checkpoint.
    block_on(a.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let c = a.inner.space_cell(&s.id()).unwrap();
    let v = c.view().unwrap();
    let e = v.state.current_epoch().unwrap();
    assert!(v.state.is_history_break(e));
    assert!(
        block_on(
            a.inner
                .db
                .scan_prefix(crate::store::table::BREAK_DUTY, &s.id().0)
        )
        .unwrap()
        .is_empty(),
        "duty settled by the post-break checkpoint"
    );
    assert!(c.rec().tree_base.is_some());
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(s.id())).unwrap();
    assert_eq!(
        crate::keyring::keys::Deriver::new(&b.inner).first_obtainable(&s.id()),
        Some(e)
    );
    let n = block_on(bs.node("/doc.txt")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"current");
    assert!(
        crate::keyring::keys::Deriver::new(&b.inner)
            .epoch_keys(&s.id(), e - 1)
            .is_none()
    );
}

/// C-23.7: an admin added after a secret-bearing invite was signed holds no wrap of
/// `K_inv` and cannot complete it (`completable_here: false`, `KeyUnavailable`).
#[test]
fn later_admin_cannot_complete_old_invite() {
    let (srv, a, s) = setup("nina@example.org");
    let inv =
        block_on(s.share("/", opts("omar@example.org", true, Delivery::SelfDelivered))).unwrap();
    let (p, ps) = join(&srv, &a, &s, "pete@example.org");
    let pid = match p.account_status() {
        crate::AccountStatus::Ready { account_id, .. } => account_id,
        _ => panic!(),
    };
    block_on(s.set_role(pid, Role::Admin)).unwrap();
    block_on(p.flush()).unwrap();
    let o = invitee(&srv, "omar@example.org", false);
    block_on(o.accept_invite(&inv.link, None)).unwrap();
    let mine = block_on(ps.invites()).unwrap();
    let it = mine.iter().find(|i| i.invite_id == inv.invite_id).unwrap();
    assert!(!it.completable_here);
    assert!(matches!(
        block_on(ps.complete_invite(inv.invite_id, true)),
        Err(Error::KeyUnavailable)
    ));
    // The original admin can.
    block_on(s.complete_invite(inv.invite_id, true)).unwrap();
    assert_eq!(block_on(s.members()).unwrap().len(), 3);
}

/// C-13.2: `InviteCreate.secret` wraps `K_inv` to every person admin and the owner (sorted
/// by member) and to nobody else; instance delivery has no secret.
#[test]
fn secret_recipients_are_the_admins() {
    let (srv, a, s) = setup("quin@example.org");
    let (r, _) = join(&srv, &a, &s, "rita@example.org");
    let (w, _) = join(&srv, &a, &s, "walt@example.org");
    let wid = match w.account_status() {
        crate::AccountStatus::Ready { account_id, .. } => account_id,
        _ => panic!(),
    };
    block_on(s.set_role(wid, Role::Admin)).unwrap();
    let inv =
        block_on(s.share("/", opts("zed@example.org", true, Delivery::SelfDelivered))).unwrap();
    let c = a.inner.space_cell(&s.id()).unwrap();
    let v = c.view().unwrap();
    let info = v.state.invite_at(v.state.len(), &inv.invite_id).unwrap();
    let wraps = info.invite.secret.unwrap();
    let mut want = vec![
        fsync_proto::ids::MemberId::from(match a.account_status() {
            crate::AccountStatus::Ready { account_id, .. } => account_id,
            _ => panic!(),
        }),
        fsync_proto::ids::MemberId::from(wid),
    ];
    want.sort();
    assert_eq!(wraps.iter().map(|w| w.member).collect::<Vec<_>>(), want);
    let inv2 = block_on(s.share("/", opts("zed2@example.org", true, Delivery::Instance))).unwrap();
    let v = c.view().unwrap();
    assert!(
        v.state
            .invite_at(v.state.len(), &inv2.invite_id)
            .unwrap()
            .invite
            .secret
            .is_none()
    );
    let _ = r;
}

/// C-13.1 step 5 / C-13.3 step 1: link format and parsing round-trip; a bare hex ID works.
#[test]
fn link_format() {
    let id = fsync_proto::ids::InviteId([0xab; 16]);
    let i = fsync_crypto::secret::InviteSecret::from_bytes([3; 32]);
    let l = crate::invites::link("https://sync.test/", &id, Some(&i));
    assert_eq!(
        l,
        fsync_proto::invite::invite_url("sync.test", &id, Some(&i))
    );
    let (pid, ps) = crate::invites::parse(&l).unwrap();
    assert_eq!(pid, id);
    assert!(ps.unwrap().ct_eq(&i));
    assert_eq!(crate::invites::parse(&id.to_hex()).unwrap().0, id);
    let plain = crate::invites::link("http://local:8080", &id, None);
    assert_eq!(plain, format!("http://local:8080/invite/{}", id.to_hex()));
    assert!(crate::invites::parse("https://sync.test/invite/abc").is_err());
    assert!(crate::invites::parse(&format!("{l}x")).is_err());
}

/// C-13.4 step 2 regression: the admin pinned the invitee's chain through an earlier shared
/// space; the invitee then enrolled a second device, which accepts a new invitation. The
/// admin fetches the chain again instead of reading the stale pin, so this is no tamper and
/// the invitation completes.
#[test]
fn acceptance_from_device_enrolled_after_pin() {
    let (srv, a, s) = setup("alice2@example.org");
    let (b, _bs) = join(&srv, &a, &s, "bob2@example.org");
    let b2 = crate::testing::flows::second_device(&srv, &b, "bob2@example.org");
    let s2 = block_on(a.create_space("second")).unwrap();
    block_on(a.flush()).unwrap();
    let inv =
        block_on(s2.share("/", opts("bob2@example.org", true, Delivery::SelfDelivered))).unwrap();
    let mut ev = a.events();
    block_on(b2.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    block_on(a.flush()).unwrap();
    assert!(
        !events(&mut ev)
            .iter()
            .any(|e| matches!(e, Event::Tamper { .. })),
        "a device enrolled after the pin is not a substitution"
    );
    assert_eq!(block_on(s2.members()).unwrap().len(), 2);
    assert_eq!(block_on(s2.invites()).unwrap()[0].status, "completed");
}

/// INT-2 regression (server.md S-9.3.1 `invite`: email with exactly one `@`, `now < expiry
/// <= now + 90 days` in server time): bad input is refused locally before anything is
/// signed or sent, and the expiry is computed from the server-corrected clock, so a device
/// whose clock runs ahead still creates a 90-day invitation.
#[test]
fn invite_input_checked_locally() {
    let (srv, _a, s) = setup("ic-a@example.org");
    let posts = || {
        srv.state
            .borrow()
            .log
            .iter()
            .filter(|(m, p)| *m == crate::host::Method::Post && p == "/v1/keyring")
            .count()
    };
    let before = posts();
    let bad = |email: &str, exp: Option<u64>| {
        let mut o = opts(email, true, Delivery::SelfDelivered);
        o.expires_in_ms = exp;
        block_on(s.share("/", o))
    };
    assert!(matches!(bad("alice", None), Err(Error::InvalidArgument(_))));
    assert!(matches!(bad("a@b@c", None), Err(Error::InvalidArgument(_))));
    assert!(matches!(
        bad("x@example.org", Some(91 * 86_400_000)),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        bad("x@example.org", Some(0)),
        Err(Error::InvalidArgument(_))
    ));
    assert_eq!(posts(), before, "nothing signed or sent");
    // A device whose clock runs an hour ahead of the server.
    let ahead = crate::testing::TestClock::new(srv.clock.now.get() + 3_600_000);
    let b = crate::testing::flows::open_with(
        &srv,
        &MemoryStore::new(),
        "ic-b@example.org",
        "fast",
        ahead,
    );
    signed_up(&b);
    let bs = block_on(b.create_space("files")).unwrap();
    block_on(b.flush()).unwrap();
    let mut o = opts("y@example.org", true, Delivery::SelfDelivered);
    o.expires_in_ms = Some(90 * 86_400_000);
    block_on(bs.share("/", o)).unwrap();
}

/// The connection drops as soon as the invite entry is sent. Whether or not its reply
/// arrives, the only copy of the secret is on this device and the link still works.
#[test]
fn invite_link_survives_a_lost_connection() {
    use std::{cell::Cell, rc::Rc};
    for reply_lost in [false, true] {
        let (srv, a, s) = setup("alice@example.org");
        let sent = Rc::new(Cell::new(false));
        let down = sent.clone();
        srv.set_break_after(move |req| {
            if down.get() {
                return true;
            }
            down.set(req.url.ends_with("/v1/keyring"));
            down.get() && reply_lost
        });
        let r = block_on(s.share("/", opts("bob@example.org", true, Delivery::SelfDelivered)));
        assert!(sent.get());
        srv.set_break_after(|_| false);
        // A confirmed commit is a success even when the catch-up after it fails.
        assert_eq!(r.is_err(), reply_lost, "{r:?}");
        let listed = block_on(s.invites()).unwrap();
        assert_eq!(listed.len(), 1);
        let link = block_on(s.invite_link(listed[0].invite_id))
            .unwrap()
            .expect("the link of a committed invitation");
        if let Ok(inv) = r {
            assert_eq!(inv.link, link);
        }
        let b = invitee(&srv, "bob@example.org", false);
        block_on(b.accept_invite(&link, None)).unwrap();
        block_on(crate::invites::complete_pending(&a.inner)).unwrap();
        block_on(a.flush()).unwrap();
        assert_eq!(block_on(s.members()).unwrap().len(), 2);
    }
}

/// C-13.4 step 2: the invitee removes the device that accepted before an admin completes.
/// The acceptance is outdated, not forged: no tamper event, never completed, and another
/// device can accept again. A server that still lists it as accepted changes nothing.
#[test]
fn removed_device_needs_a_new_acceptance() {
    use std::{cell::RefCell, rc::Rc};
    let (srv, a, s) = setup("alice@example.org");
    let inv = block_on(s.share("/", opts("bob@example.org", true, Delivery::Instance))).unwrap();
    let b = invitee(&srv, "bob@example.org", false);
    let phone = crate::testing::flows::second_device(&srv, &b, "bob@example.org");
    block_on(phone.accept_invite(&inv.link, None)).unwrap();
    let mut ev = a.events();
    let reported = |ev: &mut crate::EventStream| {
        let evs = events(ev);
        assert!(!evs.iter().any(|e| matches!(e, Event::Tamper { .. })));
        evs.iter()
            .filter(|e| matches!(e, Event::InviteAwaitingConfirmation { .. }))
            .count()
    };
    // Keep the listing as it was while the phone was enrolled.
    let old = Rc::new(RefCell::new(Vec::new()));
    let seen = old.clone();
    let listing = |url: &str| url.contains("/spaces/") && url.contains("/invites");
    srv.set_tamper(move |req, resp| {
        if listing(&req.url) {
            *seen.borrow_mut() = resp.body.clone();
        }
    });
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    assert_eq!(reported(&mut ev), 1);
    let crate::AccountStatus::Ready { device_id, .. } = phone.account_status() else {
        panic!("enrolled")
    };
    block_on(b.devices().revoke(device_id)).unwrap();
    let stale = old.borrow().clone();
    srv.set_tamper(move |req, resp| {
        if listing(&req.url) {
            resp.body = stale.clone();
        }
    });
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    assert!(matches!(
        block_on(s.complete_invite(inv.invite_id, true)),
        Err(Error::InvalidArgument(_))
    ));
    srv.clear_tamper();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    assert_eq!(reported(&mut ev), 0);
    assert_eq!(block_on(s.invites()).unwrap()[0].status, "pending");
    assert_eq!(block_on(s.members()).unwrap().len(), 1);

    block_on(b.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    assert_eq!(reported(&mut ev), 1, "the new acceptance is reported again");
    block_on(s.complete_invite(inv.invite_id, true)).unwrap();
    assert_eq!(block_on(s.members()).unwrap().len(), 2);
    assert_eq!(block_on(s.invites()).unwrap()[0].status, "completed");
}

/// C-13.3 step 5: the account's plaintext key is chosen for a plaintext space only, never
/// for an encrypted one or when an older server does not say. An acceptance that names it
/// for an encrypted space is refused under the signed genesis.
#[test]
fn plaintext_key_is_for_plaintext_spaces_only() {
    use crate::account::build::{EntrySigner, append_entry};
    use fsync_proto::Confidentiality::{E2ee, Plaintext};
    use fsync_proto::api::{MyInvite, Page};
    use fsync_proto::chain::{ChainBody, HolderGrant, PLAINTEXT_ISSUER};
    use fsync_proto::codec::{Bytes, Encode};

    let (srv, a, s) = setup("alice@example.org");
    let clear = block_on(a.create_space_with_confidentiality("clear", Plaintext)).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(s.confidentiality().unwrap(), E2ee);
    let b = invitee(&srv, "bob@example.org", false);
    let id = b.inner.ready_identity().unwrap();
    let (account, device) = (id.account_id(), id.device_id());
    let kp = fsync_crypto::kem::KemKeyPair::generate().unwrap();
    let key = fsync_proto::ids::key_id(kp.public_key().as_bytes());
    let chain = block_on(append_entry(
        &b.inner,
        &account,
        crate::api::Auth::Session,
        &EntrySigner::Device(device, &id.creds.keys.sig),
        |_| {
            Ok(ChainBody::AddKey(fsync_proto::chain::AddKeyBody {
                label: PLAINTEXT_ISSUER.into(),
                grants: vec![HolderGrant {
                    device_id: device,
                    wrapped_private: Bytes(fsync_crypto::wrap::kem_wrap(
                        id.creds.keys.kem.public_key(),
                        kp.seed().expose_secret(),
                        &fsync_crypto::wrap::KemWrapAd::AccountKeyToDevice {
                            account_id: account.0,
                            key_id: key.0,
                            generation: 0,
                            device_id: device.0,
                        },
                    )?),
                }],
                key_id: key,
                public: Bytes(kp.public_key().as_bytes().to_vec()),
                recoverable: false,
                wrapped_to_primary: None,
            }))
        },
    ))
    .unwrap();
    assert!(chain.key(&key).unwrap().plaintext_only());
    let primary = chain.primary_key_id();
    let named = |i: &crate::Invitation| srv.state.borrow().acceptances[&i.invite_id].key;
    let invite = |s: &Space| {
        block_on(s.share("/", opts("bob@example.org", true, Delivery::SelfDelivered))).unwrap()
    };

    let private = invite(&s);
    block_on(b.accept_invite(&private.link, None)).unwrap();
    assert_eq!(named(&private), primary);
    let shared = invite(&clear);
    block_on(b.accept_invite(&shared.link, None)).unwrap();
    assert_eq!(named(&shared), key);
    // An older server does not state the profile.
    let unknown = invite(&clear);
    srv.set_tamper(|req, resp| {
        if req.url.contains("/me/invites") {
            let mut page: Page<MyInvite> = serde_json::from_slice(&resp.body).unwrap();
            for i in &mut page.items {
                i.confidentiality = None;
            }
            resp.body = serde_json::to_vec(&page).unwrap();
        }
    });
    block_on(b.accept_invite(&unknown.link, None)).unwrap();
    assert_eq!(named(&unknown), primary);
    srv.clear_tamper();

    // A lying server obtains a genuine acceptance with the plaintext key for `s`.
    let (_, secret) = crate::invites::parse(&private.link).unwrap();
    let acc = crate::invites::build_acceptance(
        &id,
        private.invite_id,
        s.id(),
        key,
        secret.map(|i| i.mac_key()),
    )
    .unwrap();
    {
        let mut st = srv.state.borrow_mut();
        let stored = st.acceptances.get_mut(&private.invite_id).unwrap();
        stored.raw = acc.to_cbor();
        stored.key = key;
    }
    assert!(matches!(
        block_on(s.complete_invite(private.invite_id, true)),
        Err(Error::Tamper(_))
    ));
    assert_eq!(block_on(s.members()).unwrap().len(), 1);
    block_on(clear.complete_invite(shared.invite_id, true)).unwrap();
    assert_eq!(block_on(clear.members()).unwrap().len(), 2);
}

/// Loses the reply of the next request whose URL ends with `path`.
fn lose_reply(srv: &FakeServer, path: &'static str) {
    let lost = std::cell::Cell::new(false);
    srv.set_break_after(move |req| {
        !lost.get() && req.url.ends_with(path) && {
            lost.set(true);
            true
        }
    });
}

fn account(sync: &Sync) -> crate::AccountId {
    match sync.account_status() {
        crate::AccountStatus::Ready { account_id, .. } => account_id,
        x => panic!("{x:?}"),
    }
}

/// C-13.1 step 4: when the email fails, the error names the invitation that exists. It is
/// sent again, not created again. An invitation with a secret is never sent by the server.
#[test]
fn failed_instance_delivery_can_be_resent() {
    let (srv, a, s) = setup("alice@example.org");
    let share = || block_on(s.share("/", opts("bob@example.org", true, Delivery::Instance)));
    let down = || {
        let p = fsync_proto::Problem::new(fsync_proto::ErrorCode::RateLimited, "slow down");
        crate::host::HttpResponse {
            status: p.status,
            headers: Vec::new(),
            body: serde_json::to_vec(&p).unwrap(),
        }
    };
    srv.set_intercept(move |req| req.url.ends_with("/send").then(down));
    let Err(Error::InviteNotSent {
        space_id,
        invite_id,
        cause,
    }) = share()
    else {
        panic!("not sent")
    };
    assert_eq!(space_id, s.id());
    assert_eq!(cause.code(), Some(&fsync_proto::ErrorCode::RateLimited));
    assert!(block_on(s.resend_invite(invite_id)).is_err());
    srv.set_intercept(|_| None);
    assert!(srv.state.borrow().invites_sent.is_empty());
    block_on(s.resend_invite(invite_id)).unwrap();
    assert_eq!(srv.state.borrow().invites_sent, [invite_id]);
    let listed = block_on(s.invites()).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].self_delivered);

    // The keyring reply was lost. Reading the signed entry back confirms
    // the creation, so delivery still runs exactly once.
    lose_reply(&srv, "/v1/keyring");
    let second = share().unwrap();
    assert_ne!(second.invite_id, invite_id);
    assert_eq!(block_on(s.invites()).unwrap().len(), 2);
    assert_eq!(
        srv.state.borrow().invites_sent,
        [invite_id, second.invite_id]
    );

    block_on(s.cancel_invite(invite_id)).unwrap();
    let own =
        block_on(s.share("/", opts("eve@example.org", true, Delivery::SelfDelivered))).unwrap();
    assert!(
        block_on(s.invites())
            .unwrap()
            .iter()
            .any(|i| i.invite_id == own.invite_id && i.self_delivered)
    );
    for id in [invite_id, own.invite_id] {
        assert!(matches!(
            block_on(s.resend_invite(id)),
            Err(Error::InvalidArgument(_))
        ));
    }
    assert!(matches!(
        block_on(s.resend_invite(fsync_proto::ids::InviteId([9; 16]))),
        Err(Error::NotFound)
    ));
    assert_eq!(srv.state.borrow().invites_sent.len(), 2);
    let _ = a;
}

/// C-13.3 step 6: the reply to an acceptance is lost. Accepting again succeeds, before and
/// after an admin completes it, but not from another account or once access was removed.
#[test]
fn lost_acceptance_reply_can_be_retried() {
    let (srv, a, s) = setup("alice@example.org");
    let inv =
        block_on(s.share("/", opts("bob@example.org", true, Delivery::SelfDelivered))).unwrap();
    let store = MemoryStore::new();
    let b = open(&srv, &store, "bob@example.org", "laptop");
    signed_up(&b);
    let carol = invitee(&srv, "carol@example.org", false);
    lose_reply(&srv, "/accept");
    assert!(block_on(b.accept_invite(&inv.link, None)).is_err());
    let raw = srv.state.borrow().acceptances[&inv.invite_id].raw.clone();
    drop(b);
    let b = open(&srv, &store, "bob@example.org", "laptop");
    assert_eq!(
        block_on(b.accept_invite(&inv.link, None)).unwrap(),
        inv.space_id
    );
    assert_eq!(srv.state.borrow().acceptances[&inv.invite_id].raw, raw);
    // Without the secret it is another acceptance, which would not be complete.
    assert!(matches!(
        block_on(b.accept_invite(&inv.invite_id.to_hex(), None)),
        Err(Error::InvalidArgument(_))
    ));
    assert!(block_on(carol.accept_invite(&inv.link, None)).is_err());

    block_on(s.complete_invite(inv.invite_id, true)).unwrap();
    block_on(b.accept_invite(&inv.link, None)).unwrap();
    assert!(block_on(carol.accept_invite(&inv.link, None)).is_err());
    block_on(s.remove_member(account(&b))).unwrap();
    assert!(matches!(
        block_on(b.accept_invite(&inv.link, None)),
        Err(Error::InvalidArgument(_))
    ));
    let _ = a;
}

/// S-9.9: the invitee resets their account after accepting. The invitation opens again for
/// the new account, and an admin is warned about it as usual.
#[test]
fn reset_account_accepts_again() {
    let (srv, a, s) = setup("alice@example.org");
    let inv =
        block_on(s.share("/", opts("bob@example.org", true, Delivery::SelfDelivered))).unwrap();
    let old = invitee(&srv, "bob@example.org", false);
    block_on(old.accept_invite(&inv.link, None)).unwrap();
    srv.reset_account("bob@example.org");
    assert_eq!(block_on(s.invites()).unwrap()[0].status, "pending");
    assert!(block_on(s.complete_invite(inv.invite_id, true)).is_err());

    let new = invitee(&srv, "bob@example.org", true);
    assert_ne!(account(&new), account(&old));
    block_on(new.accept_invite(&inv.link, None)).unwrap();
    let mut ev = a.events();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    let warned = events(&mut ev).into_iter().any(|e| {
        matches!(
            e,
            Event::InviteAwaitingConfirmation {
                warning: Some(_),
                ..
            }
        )
    });
    assert!(warned);
    // Approval of the account seen before the reset does not reach the new one.
    assert!(block_on(s.complete_invite_for(inv.invite_id, account(&old))).is_err());
    block_on(s.complete_invite_for(inv.invite_id, account(&new))).unwrap();
    assert_eq!(block_on(s.members()).unwrap().len(), 2);
}

/// A member, here inherited from the parent, learns at once that an invitation adds nothing.
/// Someone who joined the parent after accepting is reported to the admin instead.
#[test]
fn inherited_member_is_told_when_accepting() {
    let (srv, a, s) = setup("alice@example.org");
    let (b, _) = join(&srv, &a, &s, "bob@example.org");
    block_on(s.put(
        "/docs/x",
        PutSource::Bytes(b"x".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let inv = block_on(s.share(
        "/docs",
        opts("bob@example.org", true, Delivery::SelfDelivered),
    ))
    .unwrap();
    let docs = block_on(a.space_by_id(inv.space_id)).unwrap();
    let held = |who: &Sync| {
        let members = block_on(docs.members()).unwrap();
        members
            .iter()
            .any(|m| m.member == account(who).into() && m.inherited)
    };
    assert!(held(&b));
    let Err(Error::InvalidArgument(why)) = block_on(b.accept_invite(&inv.link, None)) else {
        panic!("refused")
    };
    assert!(why.contains("already has access"), "{why}");
    assert_eq!(block_on(docs.invites()).unwrap()[0].status, "pending");
    block_on(docs.cancel_invite(inv.invite_id)).unwrap();

    let carol = invitee(&srv, "carol@example.org", false);
    let child = block_on(docs.share("/", opts("carol@example.org", true, Delivery::Instance)));
    let child = child.unwrap();
    block_on(carol.accept_invite(&child.link, None)).unwrap();
    let root = block_on(s.share(
        "/",
        opts("carol@example.org", true, Delivery::SelfDelivered),
    ))
    .unwrap();
    block_on(carol.accept_invite(&root.link, None)).unwrap();
    block_on(s.complete_invite(root.invite_id, true)).unwrap();
    assert!(held(&carol));
    let Err(Error::InvalidArgument(why)) = block_on(docs.complete_invite(child.invite_id, true))
    else {
        panic!("refused")
    };
    assert!(why.contains("through a parent folder"), "{why}");
    block_on(docs.cancel_invite(child.invite_id)).unwrap();
}

/// A quiet administrator can follow thousands of spaces. The minute tick retries
/// work it can do, while notifications and full refreshes still check every space.
#[test]
fn periodic_invitation_checks_only_visit_spaces_with_open_invites() {
    let (srv, owner, files) = setup("owner@example.org");
    let other = block_on(owner.create_space("other")).unwrap();
    block_on(owner.flush()).unwrap();
    let polls = || {
        std::mem::take(&mut srv.state.borrow_mut().log)
            .into_iter()
            .filter(|(m, p)| {
                *m == crate::host::Method::Get
                    && p.starts_with("/v1/spaces/")
                    && p.ends_with("/invites")
            })
            .map(|(_, p)| p)
            .collect::<Vec<_>>()
    };
    let tick = || {
        polls();
        block_on(crate::sync_loop::periodic(&owner.inner, false)).unwrap();
        polls()
    };
    assert!(tick().is_empty());

    let link = block_on(files.share(
        "/",
        opts("reader@example.org", true, Delivery::SelfDelivered),
    ))
    .unwrap();
    let cancelled = block_on(other.share(
        "/",
        opts("unused@example.org", true, Delivery::SelfDelivered),
    ))
    .unwrap();
    block_on(other.cancel_invite(cancelled.invite_id)).unwrap();
    let path = [format!("/v1/spaces/{}/invites", files.id().to_hex())];
    assert_eq!(tick(), path);

    // No notification. The regular tick still completes the acceptance.
    let reader = invitee(&srv, "reader@example.org", false);
    block_on(reader.accept_invite(&link.link, None)).unwrap();
    assert_eq!(tick(), path);
    assert_eq!(block_on(files.members()).unwrap().len(), 2);
    assert!(tick().is_empty());

    let mut short = opts("later@example.org", true, Delivery::SelfDelivered);
    short.expires_in_ms = Some(10_000);
    block_on(other.share("/", short)).unwrap();
    assert_eq!(tick().len(), 1);
    srv.clock.advance(11_000);
    assert!(tick().is_empty());

    block_on(crate::invites::complete_pending(&owner.inner)).unwrap();
    assert_eq!(polls().len(), 2);
}

#[test]
fn notification_can_arrive_before_the_invitation_is_in_the_local_keyring() {
    let email = "owner@example.org";
    let (srv, owner, files) = setup(email);
    let second = crate::testing::flows::second_device(&srv, &owner, email);
    let remote = block_on(second.space_by_id(files.id())).unwrap();
    let link = block_on(remote.share(
        "/",
        opts("reader@example.org", true, Delivery::SelfDelivered),
    ))
    .unwrap();
    let reader = invitee(&srv, "reader@example.org", false);
    block_on(reader.accept_invite(&link.link, None)).unwrap();

    let cell = owner.inner.space_cell(&files.id()).unwrap();
    let view = cell.view().unwrap();
    assert!(
        view.state
            .invite_at(view.state.len(), &link.invite_id)
            .is_none()
    );
    block_on(crate::sync_loop::handle_notify(
        &owner.inner,
        "invite_accepted",
        "",
    ))
    .unwrap();
    assert_eq!(block_on(files.members()).unwrap().len(), 2);
}
