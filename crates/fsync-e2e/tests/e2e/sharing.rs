//! Invitations, roles, removal and share links (C-20.3 E-12, E-13, E-14, E-24, E-27).

use std::time::Duration;

use fsync_client::{
    Delivery, Error, Event, KeyChoice, LinkRights, MemberKind, PutSource, Role, ShareOptions,
    Space, SpaceStatus, Sync, SyncConfig,
};
use fsync_e2e::net::Leak;
use fsync_e2e::{
    Action, DeviceOpts, Matcher, TamperTransport, TestDevice, TestEnv, calls, coverage, eventually,
    run_local,
};
use fsync_proto::api::KeyringAppend;
use fsync_proto::codec::from_slice;
use fsync_proto::json::{b64_decode, b64_encode};
use fsync_proto::keyring::{History, KeyringBody, KeyringEntry, MemberBody};
use fsync_proto::log::Batch;
use fsync_proto::op::OpKind;

use crate::util::{capture, data, put, read};

const DAY: Duration = Duration::from_secs(86_400);

/// Share options with the defaults of the scenarios.
pub fn opts(email: &str, role: Role, with_history: bool, delivery: Delivery) -> ShareOptions {
    ShareOptions {
        to_email: email.into(),
        role,
        with_history,
        delivery,
        expires_in_ms: None,
    }
}

/// Waits until `d` follows `space` and can read `path` (returns the bytes).
pub async fn wait_read(d: &TestDevice, space: fsync_client::SpaceId, path: &str) -> Vec<u8> {
    eventually(&[d], &format!("{} reads {path}", d.label), || async {
        let s = d.sync.space_by_id(space).await.ok()?;
        read(&s, path).await
    })
    .await
}

/// Invites `invitee` to `space` (self-delivered, MAC auto-completion) and waits until the
/// invitee reads `probe`. Accounts must be older than 30 days (C-13.4 step 4).
pub async fn invite_and_join(
    admin: &TestDevice,
    space: &Space,
    path: &str,
    invitee: &TestDevice,
    role: Role,
    probe: &str,
) -> fsync_client::SpaceId {
    let inv = space
        .share(
            path,
            opts(&invitee.person.email, role, true, Delivery::SelfDelivered),
        )
        .await
        .expect("share");
    let sid = invitee
        .sync
        .accept_invite(&inv.link, None)
        .await
        .expect("accept_invite");
    assert_eq!(sid, inv.space_id);
    let _ = admin;
    wait_read(invitee, sid, probe).await;
    sid
}

/// C-20.3 E-12 `invite_self_delivered_and_instance`: spec 7.4 (invitations, MAC of a
/// self-delivered secret, instance delivery waits for confirmation), C-18.8.
#[test]
fn invite_self_delivered_and_instance() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env
            .account(
                &env.person("alice@example.org"),
                "A1",
                DeviceOpts::default(),
            )
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "B1", DeviceOpts::default())
            .await;
        let carol = env
            .account(
                &env.person("carol@example.org"),
                "C1",
                DeviceOpts::default(),
            )
            .await;
        // C-13.4 step 4: accounts younger than 30 days are never completed automatically.
        env.advance(31 * DAY);
        let mut alice = alice;
        let s = alice.sync.space("team").await.expect("space");
        put(&s, "/doc.txt", b"history v1").await;
        alice.flush().await;

        // Bob: self-delivered link with the secret; Alice completes automatically.
        let inv = s
            .share(
                "/",
                opts(
                    "bob@example.org",
                    Role::Writer,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .expect("share bob");
        assert!(
            inv.link.contains('#'),
            "self-delivered links carry the secret"
        );
        assert_eq!(inv.space_id, s.id());
        let public = bob.sync.inspect_invite(&inv.link).await.expect("inspect");
        assert_eq!(public.role, Role::Writer);
        let mine = bob.sync.invitations().await.expect("my invites");
        assert!(
            mine.iter()
                .any(|i| i.invite_id == inv.invite_id && i.space_id == s.id())
        );
        let sid = bob
            .sync
            .accept_invite(&inv.link, None)
            .await
            .expect("accept");
        assert_eq!(sid, s.id());
        assert_eq!(wait_read(&bob, sid, "/doc.txt").await, b"history v1");
        let bs = bob.sync.space_by_id(sid).await.unwrap();
        let node = bs.node("/doc.txt").await.unwrap().unwrap();
        assert_eq!(node.versions().await.unwrap().len(), 1);
        // Bob writes as a writer.
        put(&bs, "/bob.txt", b"from bob").await;
        bob.flush().await;
        assert_eq!(wait_read(&alice, sid, "/bob.txt").await, b"from bob");

        // Carol: delivered by the instance (no secret): Alice must confirm.
        let inv_c = s
            .share(
                "/",
                opts("carol@example.org", Role::Reader, true, Delivery::Instance),
            )
            .await
            .expect("share carol");
        assert!(!inv_c.link.contains('#'));
        let mails = env.server.mailer.take();
        let mail = mails
            .iter()
            .find(|m| m.to == "carol@example.org")
            .expect("invitation mail");
        assert!(mail.text.contains(&inv_c.invite_id.to_hex()));
        carol
            .sync
            .accept_invite(&inv_c.invite_id.to_hex(), None)
            .await
            .expect("carol accepts");
        let ev = alice
            .wait_event(|e| {
                matches!(e, Event::InviteAwaitingConfirmation { invite, .. } if *invite == inv_c.invite_id)
            })
            .await;
        let Event::InviteAwaitingConfirmation { warning, .. } = ev else {
            unreachable!()
        };
        assert!(warning.is_none(), "Carol's account is older than 30 days");
        let views = s.invites().await.expect("invites");
        let v = views
            .iter()
            .find(|v| v.invite_id == inv_c.invite_id)
            .unwrap();
        assert_eq!(v.status, "accepted");
        s.complete_invite(inv_c.invite_id, true)
            .await
            .expect("complete carol");
        assert_eq!(wait_read(&carol, sid, "/doc.txt").await, b"history v1");

        let mut all = alice.calls();
        all.extend(bob.calls());
        all.extend(carol.calls());
        for c in coverage::E12 {
            assert!(
                all.iter().any(|(m, t)| *m == c.method && *t == c.template),
                "{c}"
            );
        }
    });
}

/// The invitee removes the phone that accepted while the admin is away. The admin sees no
/// tampering, and accepting again from another device completes with the original link.
#[test]
fn accepting_device_removed_before_completion() {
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
        let phone = env
            .second_device(&bob, "B2", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        env.advance(31 * DAY);
        let s = alice.sync.space("team").await.unwrap();
        put(&s, "/doc.txt", b"shared").await;
        alice.flush().await;
        let inv = s
            .share(
                "/",
                opts(
                    "bob@example.org",
                    Role::Writer,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        alice.net.set_offline(true);
        phone.sync.accept_invite(&inv.link, None).await.unwrap();
        let fsync_client::AccountStatus::Ready { device_id, .. } = phone.sync.account_status()
        else {
            panic!("enrolled")
        };
        bob.sync.devices().revoke(device_id).await.unwrap();
        alice.drain_events();
        alice.net.set_offline(false);
        alice.flush().await;
        assert_eq!(s.invites().await.unwrap()[0].status, "pending");
        assert_eq!(s.members().await.unwrap().len(), 1);

        bob.sync.accept_invite(&inv.link, None).await.unwrap();
        assert_eq!(wait_read(&bob, s.id(), "/doc.txt").await, b"shared");
        assert!(
            !alice
                .drain_events()
                .iter()
                .any(|e| matches!(e, Event::Tamper { .. }))
        );
    });
}

/// C-20.3 E-13 `invite_without_history_new_account`: spec 7.4 (new-account warning with a
/// safety number), C-14.1 (history break: new epoch, rewraps, post-break checkpoint),
/// spec 4.4 (no access to earlier epochs), API `GET /v1/spaces/{id}/usage`.
#[test]
fn invite_without_history_new_account() {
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
        let s = alice.sync.space("hist").await.expect("space");
        put(&s, "/f.txt", b"old version").await;
        put(&s, "/proj/p.txt", b"project old").await;
        alice.flush().await;
        // Bob joins with history before the promotion; he is inherited in the child S'.
        invite_and_join(&alice, &s, "/", &bob, Role::Writer, "/f.txt").await;
        // Promote /proj into a mounted child S' by sharing it with Carol.
        let carol = env
            .account(
                &env.person("carol@example.org"),
                "C1",
                DeviceOpts::default(),
            )
            .await;
        env.advance(31 * DAY);
        let child = invite_and_join(&alice, &s, "/proj", &carol, Role::Reader, "/p.txt").await;
        assert_ne!(child, s.id());
        let old_f = s
            .node("/f.txt")
            .await
            .unwrap()
            .unwrap()
            .versions()
            .await
            .unwrap()[0]
            .id;
        let cs = alice.sync.space_by_id(child).await.unwrap();
        let old_p = cs
            .node("/p.txt")
            .await
            .unwrap()
            .unwrap()
            .versions()
            .await
            .unwrap()[0]
            .id;

        // Dave: a new account, invited without history.
        let dave = env
            .account(&env.person("dave@example.org"), "D1", DeviceOpts::default())
            .await;
        let keyring_before = alice.sync.debug_state(s.id()).await.unwrap().keyring_n;
        let inv = s
            .share(
                "/",
                opts(
                    "dave@example.org",
                    Role::Writer,
                    false,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .expect("share dave");
        dave.sync
            .accept_invite(&inv.link, None)
            .await
            .expect("accept");
        let ev = alice
            .wait_event(|e| {
                matches!(e, Event::InviteAwaitingConfirmation { invite, .. } if *invite == inv.invite_id)
            })
            .await;
        let Event::InviteAwaitingConfirmation { warning, .. } = ev else {
            unreachable!()
        };
        let w = warning.expect("spec 7.4: a new account is warned about");
        let dave_member = alice
            .sync
            .space_by_id(s.id())
            .await
            .unwrap()
            .members()
            .await
            .unwrap();
        assert!(
            !dave_member
                .iter()
                .any(|m| m.member == dave.account().into())
        );
        assert_eq!(
            w.safety_number,
            fsync_client::safety_number(&alice.account(), &dave.account())
        );
        let appends = capture(&alice.net, Matcher::call(calls::KEYRING_APPEND));
        let log_posts = capture(&alice.net, Matcher::append());
        s.complete_invite(inv.invite_id, true)
            .await
            .expect("complete");
        alice.flush().await;
        // C-14.1: one request with Dave's add and a break epoch in S, then Dave's inherited
        // add and a break epoch of S' (new mount key in both spaces).
        let completion: KeyringAppend = appends
            .borrow()
            .iter()
            .filter_map(|r| from_slice::<KeyringAppend>(&r.body).ok())
            .find(|ka| {
                ka.entries.iter().any(|e| {
                    matches!(&e.body, KeyringBody::Member(MemberBody::Add(a))
                        if a.record.member == dave.account().into())
                })
            })
            .expect("the completion request");
        let dave_id: fsync_client::MemberId = dave.account().into();
        let in_space = |sp: fsync_client::SpaceId| -> Vec<&KeyringEntry> {
            completion
                .entries
                .iter()
                .filter(|e| e.space_id == sp)
                .collect()
        };
        let parent_entries = in_space(s.id());
        let child_entries = in_space(child);
        assert!(
            parent_entries.iter().any(|e| matches!(&e.body,
                KeyringBody::Member(MemberBody::Add(a))
                    if a.record.member == dave_id && !a.record.inherited && a.wraps.is_empty())),
            "S: Dave's direct add without history"
        );
        let parent_break = parent_entries
            .iter()
            .find_map(|e| match &e.body {
                KeyringBody::Epoch(ep) => Some((e.n, ep.clone())),
                _ => None,
            })
            .expect("S: break epoch");
        assert!(parent_break.1.mount_public.is_some(), "S: new mount key");
        assert!(parent_break.1.history.is_some(), "S: HistoryBridge");
        let ci = child_entries
            .iter()
            .position(|e| {
                matches!(&e.body,
                KeyringBody::Member(MemberBody::Add(a))
                    if a.record.member == dave_id && a.record.inherited && a.wraps.is_empty())
            })
            .expect("S': Dave's inherited add");
        let (child_break_n, child_break) = match child_entries.get(ci + 1).map(|e| (e.n, &e.body)) {
            Some((n, KeyringBody::Epoch(ep))) => (n, ep.clone()),
            other => panic!("S': the inherited add is followed by a break epoch: {other:?}"),
        };
        assert!(child_break.mount_public.is_some(), "S': new mount key");
        assert!(child_break.parent_wrap.is_some(), "S': parent wrap");
        assert!(child_break.history.is_some(), "S': HistoryBridge");
        assert!(
            !child_break.wraps.iter().any(|w| w.member == dave_id),
            "S': the inherited new member gets no epoch wrap"
        );
        let entry_pos = |e: &KeyringEntry| completion.entries.iter().position(|x| x == e);
        assert!(
            entry_pos(parent_entries[0]) < entry_pos(child_entries[0]),
            "a parent's entries come before its children's"
        );
        // Then the rewraps and a post-break checkpoint, in S and in S'.
        let st = alice.sync.debug_state(s.id()).await.unwrap();
        assert!(
            st.keyring_n >= keyring_before + 3,
            "member, epoch, checkpoint entries"
        );
        let cs_alice = alice.sync.space_by_id(child).await.unwrap();
        eventually(&[&alice], "S' rewraps and checkpoint", || async {
            let rewraps = log_posts
                .borrow()
                .iter()
                .filter_map(|r| from_slice::<Batch>(&crate::util::batch_body(r)).ok())
                .any(|b| {
                    b.space_id == child
                        && b.ops
                            .iter()
                            .any(|o| o.kind() == OpKind::Rewrap && o.epoch == child_break.epoch)
                });
            let cps = cs_alice.checkpoints().await.ok()?;
            (rewraps && cps.iter().any(|c| c.keyring_n > child_break_n)).then_some(())
        })
        .await;
        eventually(&[&alice], "S rewraps and checkpoint", || async {
            let rewraps = log_posts
                .borrow()
                .iter()
                .filter_map(|r| from_slice::<Batch>(&crate::util::batch_body(r)).ok())
                .any(|b| {
                    b.space_id == s.id()
                        && b.ops
                            .iter()
                            .any(|o| o.kind() == OpKind::Rewrap && o.epoch == parent_break.1.epoch)
                });
            let cps = s.checkpoints().await.ok()?;
            (rewraps && cps.iter().any(|c| c.keyring_n > parent_break.0)).then_some(())
        })
        .await;

        // Dave reads the heads but not older versions.
        assert_eq!(wait_read(&dave, s.id(), "/f.txt").await, b"old version");
        let ds = dave.sync.space_by_id(s.id()).await.unwrap();
        let n = ds.node("/f.txt").await.unwrap().unwrap();
        // Alice writes a second version: Dave reads it; the first stays out of reach.
        let an = s.node("/f.txt").await.unwrap().unwrap();
        an.write(
            fsync_client::PutSource::Bytes(b"new version".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
        alice.flush().await;
        eventually(&[&dave], "Dave sees v2", || async {
            (n.read_all().await.ok()? == b"new version").then_some(())
        })
        .await;
        assert!(
            matches!(n.at(old_f).await, Err(Error::KeyUnavailable)),
            "pre-grant version: KeyUnavailable"
        );
        // In S' too: Dave reads the head, not the pre-grant version.
        assert_eq!(wait_read(&dave, child, "/p.txt").await, b"project old");
        let dcs = dave.sync.space_by_id(child).await.unwrap();
        let dp = dcs.node("/p.txt").await.unwrap().unwrap();
        let bp = alice
            .sync
            .space_by_id(child)
            .await
            .unwrap()
            .node("/p.txt")
            .await
            .unwrap()
            .unwrap();
        bp.write(
            fsync_client::PutSource::Bytes(b"project new".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
        alice.flush().await;
        eventually(&[&dave], "Dave sees p v2", || async {
            (dp.read_all().await.ok()? == b"project new").then_some(())
        })
        .await;
        assert!(
            matches!(dp.at(old_p).await, Err(Error::KeyUnavailable)),
            "pre-grant version of S': KeyUnavailable"
        );
        // Bob (pre-grant, inherited in S') still reads the old version of S' through the
        // HistoryBridge parent wrap.
        let bob_child = eventually(&[&bob], "Bob follows S'", || async {
            bob.sync.space_by_id(child).await.ok()
        })
        .await;
        let bob_p = eventually(&[&bob], "Bob sees p v2", || async {
            let n = bob_child.node("/p.txt").await.ok()??;
            (n.read_all().await.ok()? == b"project new").then_some(n)
        })
        .await;
        let old = bob_p.at(old_p).await.expect("old version listed for Bob");
        assert_eq!(
            old.read_all().await.expect("Bob reads history"),
            b"project old"
        );

        // Dave writes; the admin sees his bytes in the space usage.
        put(&ds, "/dave.bin", &data("dave", 100_000)).await;
        dave.flush().await;
        let usage = eventually(&[&alice], "Dave's usage", || async {
            let u = s.usage().await.ok()?;
            u.writers
                .iter()
                .find(|w| w.account_id == dave.account() && w.bytes >= 100_000)
                .cloned()
        })
        .await;
        assert!(usage.bytes >= 100_000);
        alice.assert_called(coverage::E13);
    });
}

/// C-20.3 E-14 `invite_substitution_detected`: spec 7.4 (the MAC binds the acceptance to
/// the secret holder), C-13.4 step 3 (no completion, `Tamper(ServerResponse)`).
#[test]
fn invite_substitution_detected() {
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
        let mallory = env
            .account(
                &env.person("mallory@example.org"),
                "M1",
                DeviceOpts::default(),
            )
            .await;
        env.advance(31 * DAY);
        let s = alice.sync.space("subst").await.expect("space");
        put(&s, "/secret.txt", b"secret").await;
        alice.flush().await;
        let inv = s
            .share(
                "/",
                opts(
                    "bob@example.org",
                    Role::Writer,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        let forged = mallory
            .sync
            .debug_build_acceptance(inv.invite_id, s.id(), None)
            .expect("forged acceptance");
        let mallory_id = mallory.account();
        let mallory_key = mallory
            .sync
            .devices()
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|d| d.this_device)
            .unwrap()
            .keys[0];
        // The server substitutes Mallory's acceptance in Alice's view.
        let rule = alice
            .net
            .on_http(Matcher::call(calls::INVITES_ADMIN), move |_, resp| {
                let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body) else {
                    return Action::Keep;
                };
                if let Some(items) = v["items"].as_array_mut() {
                    for it in items {
                        if it["acceptance"].is_object() {
                            it["acceptance"]["raw"] = serde_json::json!(b64_encode(&forged));
                            it["acceptance"]["account_id"] = serde_json::json!(mallory_id.to_hex());
                            it["acceptance"]["account_key_id"] =
                                serde_json::json!(mallory_key.to_hex());
                        }
                    }
                }
                resp.body = serde_json::to_vec(&v).unwrap();
                Action::Keep
            });
        bob.sync
            .accept_invite(&inv.link, None)
            .await
            .expect("bob accepts");
        let ev = alice
            .wait_event(|e| matches!(e, Event::Tamper { .. }))
            .await;
        let Event::Tamper { report, .. } = ev else {
            unreachable!()
        };
        assert_eq!(report.check, fsync_client::TamperCheck::ServerResponse);
        alice.flush().await;
        let members = s.members().await.unwrap();
        assert!(!members.iter().any(|m| m.member == mallory_id.into()));
        assert!(!members.iter().any(|m| m.member == bob.account().into()));

        // The genuine acceptance completes once the server stops substituting.
        alice.net.remove(rule);
        // The run loop may complete it first (C-13.4: on a space-list refresh).
        match s.complete_invite(inv.invite_id, false).await {
            Ok(()) => {}
            Err(Error::InvalidArgument(m)) if m.contains("already a member") => {}
            Err(e) => panic!("complete: {e:?}"),
        }
        assert_eq!(wait_read(&bob, s.id(), "/secret.txt").await, b"secret");
        let members = s.members().await.unwrap();
        assert!(members.iter().any(|m| m.member == bob.account().into()));
        assert!(!members.iter().any(|m| m.member == mallory_id.into()));
    });
}

/// An authorized device that syncs only when the test flushes it, over HTTP (its
/// responses feed a [`Leak`]).
fn observer_opts() -> DeviceOpts {
    DeviceOpts {
        realtime: false,
        run: false,
        ..DeviceOpts::default()
    }
}

/// Spec 7.7 / 4.4: no keyring entry after index `last_before` (the last entry before the
/// removal: the removal and everything after it) wraps a key to `removed`, so a leaked
/// keyring gives it nothing.
fn assert_key_excluded(leak: &Leak, last_before: i64, removed: fsync_client::MemberId) {
    let entries = leak.entries_from(u32::try_from(last_before + 1).unwrap());
    assert!(
        entries.iter().any(|e| matches!(&e.body, KeyringBody::Member(MemberBody::Remove { member }) if *member == removed)),
        "the removal is among the leaked entries"
    );
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.body, KeyringBody::Epoch(_))),
        "a new epoch follows the removal"
    );
    for e in &entries {
        match &e.body {
            KeyringBody::Epoch(ep) => {
                assert!(
                    !ep.wraps.iter().any(|w| w.member == removed),
                    "epoch {} wraps SEK to the removed member",
                    ep.epoch
                );
                if let Some(History::Bridge { wraps, .. }) = &ep.history {
                    assert!(!wraps.iter().any(|w| w.member == removed));
                }
            }
            KeyringBody::Member(MemberBody::Add(a)) => {
                assert_ne!(a.record.member, removed, "the removed member is re-added");
            }
            _ => {}
        }
    }
}

/// C-20.3 E-24 `three_accounts_roles_and_removal`: spec 7.2 (roles), 6.5 step 3
/// (`not_writer`), 7.7 (removal: new epoch and DK, removed member keeps old content only).
#[test]
fn three_accounts_roles_and_removal() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env
            .account(
                &env.person("alice@example.org"),
                "A1",
                DeviceOpts::default(),
            )
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "B1", DeviceOpts::default())
            .await;
        let carol = env
            .account(
                &env.person("carol@example.org"),
                "C1",
                DeviceOpts::default(),
            )
            .await;
        env.advance(31 * DAY);
        let s = alice.sync.space("roles").await.expect("space");
        put(&s, "/a.txt", b"alice").await;
        alice.flush().await;
        let sid = invite_and_join(&alice, &s, "/", &bob, Role::Writer, "/a.txt").await;
        invite_and_join(&alice, &s, "/", &carol, Role::Writer, "/a.txt").await;
        let bs = bob.sync.space_by_id(sid).await.unwrap();
        put(&bs, "/bob-old.txt", b"bob before removal").await;
        bob.flush().await;
        wait_read(&alice, sid, "/bob-old.txt").await;

        // Forced send: Carol queues a write while still a writer, offline; Alice makes her a
        // reader; Carol's batch reaches the server and is refused with `not_writer`.
        let cs = carol.sync.space_by_id(sid).await.unwrap();
        carol.net.set_offline(true);
        put(&cs, "/carol.txt", b"carol").await;
        s.set_role(carol.account(), Role::Reader)
            .await
            .expect("demote");
        alice.flush().await;
        let mut carol = carol;
        carol.net.set_offline(false);
        let ev = carol
            .wait_event(|e| matches!(e, Event::WriteBlocked { .. }))
            .await;
        let Event::WriteBlocked { code, .. } = ev else {
            unreachable!()
        };
        assert_eq!(code, fsync_proto::ErrorCode::NotWriter);
        carol.flush().await;
        assert!(
            matches!(
                cs.put(
                    "/again.txt",
                    fsync_client::PutSource::Bytes(vec![1]),
                    Default::default()
                )
                .await,
                Err(Error::InvalidArgument(_))
            ),
            "spec 7.2: readers are refused locally"
        );

        // Remove Bob: new epoch; Bob loses the space and cannot read new content.
        let before = alice.sync.debug_state(sid).await.unwrap().keyring_n;
        s.remove_member(bob.account()).await.expect("remove bob");
        alice.flush().await;
        let after = alice.sync.debug_state(sid).await.unwrap().keyring_n;
        assert!(after >= before + 2, "removal + epoch");
        put(&s, "/after.txt", b"after removal").await;
        alice.flush().await;
        assert_eq!(wait_read(&carol, sid, "/after.txt").await, b"after removal");
        eventually(&[&bob], "Bob loses the space", || async {
            let l = bob.sync.spaces().await.ok()?;
            (!l.iter().any(|i| i.space_id == sid)).then_some(())
        })
        .await;
        let _ = bob.sync.flush().await;
        assert!(
            read(&bs, "/after.txt").await.is_none(),
            "Bob cannot read new content"
        );

        // Spec 7.7 / 4.4 with a leaking server (spec 2.3): Bob is served the genuine
        // keyring and log after his removal. He verifies them but holds no key of the new
        // epoch, so the new content stays unreadable.
        let obs = env
            .second_device(&alice, "A-obs", observer_opts(), KeyChoice::Primary)
            .await;
        let leak = Leak::record(&obs.net, sid);
        let os = obs.sync.space_by_id(sid).await.unwrap();
        obs.flush().await;
        assert_eq!(
            read(&os, "/after.txt").await.as_deref(),
            Some(&b"after removal"[..])
        );
        let alice_st = alice.sync.debug_state(sid).await.unwrap();
        assert!(leak.last_seq() >= alice_st.seq);
        assert_key_excluded(&leak, before, bob.account().into());
        leak.serve(&bob.net, sid);
        let bob_before = bob.sync.debug_state(sid).await.unwrap();
        eventually(&[&bob], "Bob verifies the leaked keyring", || async {
            let st = bob.sync.debug_state(sid).await.ok()?;
            (st.keyring_n >= after).then_some(())
        })
        .await;
        let _ = bob.sync.flush().await;
        assert_eq!(
            bs.status(),
            SpaceStatus::KeyUnavailable,
            "no key for the new epoch"
        );
        let bob_after = bob.sync.debug_state(sid).await.unwrap();
        assert!(
            bob_after.seq < leak.last_seq(),
            "the new batches are not applied"
        );
        assert!(bob_after.seq >= bob_before.seq);
        assert!(
            read(&bs, "/after.txt").await.is_none(),
            "Bob cannot decrypt new content"
        );
        let mut bob = bob;
        assert!(
            !bob.drain_events()
                .iter()
                .any(|e| matches!(e, Event::Tamper { .. })),
            "genuine bytes are not a tamper finding"
        );
        // Others still read Bob's old versions.
        assert_eq!(
            read(&s, "/bob-old.txt").await.unwrap(),
            b"bob before removal"
        );
        assert_eq!(
            read(&cs, "/bob-old.txt").await.unwrap(),
            b"bob before removal"
        );
    });
}

/// C-20.3 E-27 `share_link_read_only`: spec 7.6 (read-only links, M1), C-14.6 (promotion,
/// link member, `open_link` without an account, link auth refused for writes, removal).
#[test]
fn share_link_read_only() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let alice = env
            .account(
                &env.person("alice@example.org"),
                "A1",
                DeviceOpts::default(),
            )
            .await;
        let s = alice.sync.space("links").await.expect("space");
        put(&s, "/pub/file.txt", b"shared by link").await;
        put(&s, "/private.txt", b"not shared").await;
        alice.flush().await;
        let node = s.node("/pub/file.txt").await.unwrap().unwrap();
        let link = node.share_link(LinkRights::Read).await.expect("share_link");
        assert_ne!(
            link.space_id,
            s.id(),
            "the file was promoted to its own space"
        );
        alice.flush().await;

        // A client with no account opens the link.
        let dir = tempfile::tempdir().unwrap();
        let net = fsync_e2e::TamperHandle::default();
        let host = fsync_client::Host::new(
            TamperTransport::new(net.clone()),
            fsync_client_native::FileStore::open(dir.path()).unwrap(),
            env.clock(0),
        );
        let cfg: SyncConfig = env.config("link", &DeviceOpts::default());
        let ls = Sync::open_link(cfg, host, &link.url)
            .await
            .expect("open_link");
        assert_eq!(ls.space_id(), link.space_id);
        // The promoted file is the ROOT of S' (C-14.2 step 3); its content is the file.
        let bytes = ls.read_all("/").await.expect("read via link");
        assert_eq!(bytes, b"shared by link");
        let root = fsync_tree::ROOT;
        let version = ls
            .directory()
            .await
            .unwrap()
            .entry(root)
            .await
            .unwrap()
            .version
            .unwrap();
        let mut preview = ls.read_node_range(root, version, (7, 9)).await.unwrap();
        assert_eq!(preview.read_to_end().await.unwrap(), b"by");
        let mut stale = ls
            .read_node_range(root, fsync_client::VersionId([1; 32]), (0, 2))
            .await
            .unwrap();
        assert!(matches!(stale.read_to_end().await, Err(Error::NotFound)));

        // Link auth cannot append (API Conventions: links may call read calls only).
        let secret_b64 = link.url.split('#').nth(1).expect("secret fragment");
        let secret: [u8; 32] = b64_decode(secret_b64).unwrap().try_into().unwrap();
        let bearer = fsync_crypto::secret::LinkSecret::from_bytes(secret).bearer();
        let client = reqwest::Client::new();
        let r = client
            .post(format!(
                "{}/v1/spaces/{}/log",
                env.server.url,
                link.space_id.to_hex()
            ))
            .header(
                "authorization",
                format!("FSync-Link {}", b64_encode(bearer.expose_secret())),
            )
            .header("content-type", "application/cbor")
            .body(vec![0xa0])
            .send()
            .await
            .unwrap();
        assert!(
            matches!(r.status().as_u16(), 401 | 403),
            "status {}",
            r.status()
        );

        // Removing the link (C-14.3): new epoch; the link cannot read new content.
        let cs = alice.sync.space_by_id(link.space_id).await.unwrap();
        let link_member = cs
            .members()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.kind == MemberKind::Link)
            .expect("link member");
        let before = alice
            .sync
            .debug_state(link.space_id)
            .await
            .unwrap()
            .keyring_n;
        cs.remove_link(link_member.member)
            .await
            .expect("remove link");
        let root = cs.node("/").await.unwrap().unwrap();
        root.write(
            PutSource::Bytes(b"after the link was removed".to_vec()),
            Default::default(),
        )
        .await
        .expect("new version");
        alice.flush().await;
        let _ = ls.sync().await;
        if let Ok(b) = ls.read_all("/").await {
            assert_ne!(
                b, b"after the link was removed",
                "the removed link read new content"
            );
        }

        // Spec 7.7 / 4.4 with a leaking server (spec 2.3): the link client is served the
        // genuine keyring and log after the removal; it holds no key of the new epoch.
        let obs = env
            .second_device(&alice, "A-obs", observer_opts(), KeyChoice::Primary)
            .await;
        let leak = Leak::record(&obs.net, link.space_id);
        let os = obs.sync.space_by_id(link.space_id).await.unwrap();
        obs.flush().await;
        assert_eq!(
            os.node("/")
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"after the link was removed"
        );
        assert_key_excluded(&leak, before, link_member.member);
        leak.serve(&net, link.space_id);
        net.clear_calls();
        let _ = ls.sync().await;
        let _ = ls.sync().await;
        assert!(
            net.count(calls::KEYRING_GET) > 0 && net.count(calls::LOG_GET) > 0,
            "the leaked space was fetched"
        );
        assert_eq!(
            ls.read_all("/")
                .await
                .expect("the last state it could open"),
            b"shared by link",
            "the removed link cannot decrypt the new version"
        );
    });
}
