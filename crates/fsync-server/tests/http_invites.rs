//! Invitations over HTTP (API Invitations; server.md S-9.9, S-9.3.1 `invite`/`member`,
//! S-10.7; spec 7.4).

mod common;
mod support;

use common::{Acct, H, Sess};
use fsync_proto::keyring::Role;
use reqwest::Method;
use serde_json::{Value, json};
use support::*;

async fn person(h: &H, email: &str) -> (Acct, Sess) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    (a, s)
}

async fn create(h: &H, a: &Acct, s: &Sess) -> Sp {
    let (mut sp, g) = Sp::genesis(a, &[]);
    let e0 = sp.epoch(a, false);
    h.scbor(s, "/v1/spaces", space_create(&g, &e0)).await.ok();
    sp
}

async fn keyring(h: &H, s: &Sess, entries: Vec<Vec<u8>>) -> common::R {
    h.scbor(
        s,
        "/v1/keyring",
        keyring_append(entries, vec![], vec![], None),
    )
    .await
}

fn exp_in(h: &H, secs: u64) -> u64 {
    (h.now_ms() / 1000) as u64 + secs
}

/// spec 7.4 steps 1-4 / server.md S-10.7: invite entry, send (mail with the link),
/// public view, accept with the invited verified email, admin listing with the signed
/// acceptance, completion by the member entry.
#[tokio::test]
async fn invitation_flow() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s).await;
    let (b, bs) = person(&h, "Bob@Example.org").await;
    let inv = [0x11; 16];
    let invh = hex::encode(inv);
    let e = sp.invite(
        inv,
        "bob@example.ORG",
        Role::Writer,
        exp_in(&h, 7 * 86_400),
        &a,
    );
    keyring(&h, &s, vec![e]).await.ok();

    // Public view.
    let v = h.get(&format!("/v1/invites/{invh}")).await.ok();
    assert_eq!(v["invite_id"], invh);
    assert_eq!(v["namespace"], NS);
    assert_eq!(v["namespace_name"], Value::Null);
    assert_eq!(v["inviter_email"], "alice@example.org");
    assert_eq!(v["role"], "writer");
    assert_eq!(v["status"], "pending");
    h.get(&format!("/v1/invites/{}", hex::encode([0x12u8; 16])))
        .await
        .expect(404, "not_found");
    h.get("/v1/invites/xyz")
        .await
        .expect(400, "invalid_request");
    let page = h.get(&format!("/invite/{invh}")).await;
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(&page.body).contains("alice@example.org"));

    // Send: admin only; mail with the link on its own line (S-9.9, S-14).
    let send = format!("/v1/spaces/{}/invites/{invh}/send", sp.hex());
    h.sjson(&bs, Method::POST, &send, &json!({}))
        .await
        .expect(403, "not_member");
    let r = h
        .sjson(&s, Method::POST, &send, &json!({"locale": "en"}))
        .await;
    assert_eq!(r.status, 202, "{}", String::from_utf8_lossy(&r.body));
    let mails = h.srv.mailer.take();
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].to, "bob@example.ORG");
    assert!(
        mails[0]
            .subject
            .starts_with("alice@example.org invited you to")
    );
    assert!(
        mails[0]
            .text
            .lines()
            .any(|l| l == format!("{}/invite/{invh}", h.srv.url))
    );

    // Listed for the invitee (verified email, ASCII case-insensitive).
    let mine = h.sget(&bs, "/v1/me/invites").await.ok();
    assert_eq!(mine["items"][0]["invite_id"], invh);
    assert_eq!(mine["items"][0]["space_id"], sp.hex());

    // A different verified email cannot accept (spec 7.4 step 3).
    let (c, cs) = person(&h, "carol@example.org").await;
    let acc_c = acceptance(&c, sp.id, inv);
    h.scbor(&cs, &format!("/v1/invites/{invh}/accept"), acc_c)
        .await
        .expect(403, "invite_email_mismatch");
    // An acceptance naming another account → invalid_request.
    let acc_c = acceptance(&c, sp.id, inv);
    h.scbor(&bs, &format!("/v1/invites/{invh}/accept"), acc_c)
        .await
        .expect(400, "invalid_request");
    // Tampered signature → unauthorized.
    let mut bad = acceptance(&b, sp.id, inv);
    let n = bad.len();
    // The signature is the second map value ("mac" absent: "sig" first after the head);
    // flip a byte well inside it.
    bad[40] ^= 1;
    let r = h
        .scbor(&bs, &format!("/v1/invites/{invh}/accept"), bad)
        .await;
    assert!(r.status == 401 || r.status == 400, "{}", r.status);
    let _ = n;

    let acc = acceptance(&b, sp.id, inv);
    let r = h
        .scbor(&bs, &format!("/v1/invites/{invh}/accept"), acc.clone())
        .await;
    assert_eq!(r.status, 202, "{}", String::from_utf8_lossy(&r.body));
    h.scbor(&bs, &format!("/v1/invites/{invh}/accept"), acc.clone())
        .await
        .expect(409, "invite_used");
    h.sjson(&s, Method::POST, &send, &json!({}))
        .await
        .expect(409, "invite_used");

    // Admin listing carries the signed acceptance.
    let list = h
        .sget(&s, &format!("/v1/spaces/{}/invites", sp.hex()))
        .await
        .ok();
    let it = &list["items"][0];
    assert_eq!(it["status"], "accepted");
    assert_eq!(it["email"], "bob@example.ORG");
    assert_eq!(it["with_history"], true);
    assert_eq!(it["acceptance"]["account_id"], b.hex());
    assert_eq!(it["acceptance"]["raw"], fsync_proto::json::b64_encode(&acc));
    h.sget(&bs, &format!("/v1/spaces/{}/invites", sp.hex()))
        .await
        .expect(403, "not_member");

    // A member add naming the invite with another role → invalid; with the role → done.
    let mut wrong = sp.clone();
    let add = wrong.add_member(record(&b, Role::Reader, false), &a, Some(inv));
    keyring(&h, &s, vec![add])
        .await
        .expect(400, "invalid_request");
    let add = sp.add_member(record(&b, Role::Writer, false), &a, Some(inv));
    keyring(&h, &s, vec![add]).await.ok();
    let v = h.get(&format!("/v1/invites/{invh}")).await.ok();
    assert_eq!(v["status"], "completed");
    h.sget(&bs, &format!("/v1/spaces/{}", sp.hex())).await.ok();
}

/// Removing the device that accepted returns the invite to pending for everyone who can see
/// it, and another device of the invitee can then accept.
#[tokio::test]
async fn removing_the_accepting_device_reopens_the_invite() {
    use fsync_proto::chain::Signer;
    use fsync_proto::ids::DeviceId;
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s).await;
    let (mut b, bs) = person(&h, "bob@example.org").await;
    let phone = common::Dev::new();
    let laptop = Signer::Device(DeviceId(b.dev.id));
    let e = b.entry(common::enroll_body(&phone), laptop, &b.dev.sig);
    h.append(&bs, &mut b, e).await.ok();
    let body = common::add_key_body(&phone.id);
    let fsync_proto::chain::ChainBody::AddKey(k) = &body else {
        unreachable!()
    };
    let key = k.key_id;
    let e = b.entry(body, laptop, &b.dev.sig);
    h.append(&bs, &mut b, e).await.ok();

    let inv = [0x41; 16];
    let invh = hex::encode(inv);
    let e = sp.invite(inv, "bob@example.org", Role::Writer, exp_in(&h, 3600), &a);
    keyring(&h, &s, vec![e]).await.ok();
    let mut acc: fsync_proto::invite::Acceptance =
        fsync_proto::from_slice(&acceptance(&b, sp.id, inv)).unwrap();
    acc.device_id = DeviceId(phone.id);
    acc.account_key_id = key;
    acc.sign(&phone.sig).unwrap();
    let accept = format!("/v1/invites/{invh}/accept");
    let r = h
        .scbor(&bs, &accept, fsync_proto::codec::Encode::to_cbor(&acc))
        .await;
    assert_eq!(r.status, 202, "{}", String::from_utf8_lossy(&r.body));
    h.scbor(&bs, &accept, acceptance(&b, sp.id, inv))
        .await
        .expect(409, "invite_used");

    let e = b.entry(common::remove_device_body(phone.id), laptop, &b.dev.sig);
    h.append(&bs, &mut b, e).await.ok();
    let admin = format!("/v1/spaces/{}/invites", sp.hex());
    let list = h.sget(&s, &admin).await.ok();
    assert_eq!(list["items"][0]["status"], "pending");
    assert_eq!(list["items"][0]["acceptance"], Value::Null);
    let public = h.get(&format!("/v1/invites/{invh}")).await.ok();
    assert_eq!(public["status"], "pending");
    // The profile is for the invitee only.
    assert!(public.get("confidentiality").is_none());
    let mine = h.sget(&bs, "/v1/me/invites").await.ok();
    assert_eq!(mine["items"][0]["status"], "pending");
    assert_eq!(mine["items"][0]["confidentiality"], "e2ee");
    // The outdated acceptance cannot be sent again, and only the invited address accepts.
    h.scbor(&bs, &accept, fsync_proto::codec::Encode::to_cbor(&acc))
        .await
        .expect(403, "key_not_held");
    let (c, cs) = person(&h, "carol@example.org").await;
    h.scbor(&cs, &accept, acceptance(&c, sp.id, inv))
        .await
        .expect(403, "invite_email_mismatch");

    let r = h.scbor(&bs, &accept, acceptance(&b, sp.id, inv)).await;
    assert_eq!(r.status, 202, "{}", String::from_utf8_lossy(&r.body));
    let list = h.sget(&s, &admin).await.ok();
    assert_eq!(list["items"][0]["status"], "accepted");
    let add = sp.add_member(record(&b, Role::Writer, false), &a, Some(inv));
    keyring(&h, &s, vec![add]).await.ok();
}

/// server.md S-9.9 / S-10.7: expiry is computed at read time (`invite_expired` on send
/// and accept), cancelled invites are `invite_used`, and `S-9.3.1 invite` rejects bad
/// emails, roles, expiries and duplicate ids.
#[tokio::test]
async fn expiry_cancel_and_create_rules() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s).await;
    let (b, _bs) = person(&h, "bob@example.org").await;

    // Create rules.
    for (email, role, exp) in [
        ("no-at-sign", Role::Reader, exp_in(&h, 3600)),
        ("a@b@c", Role::Reader, exp_in(&h, 3600)),
        ("x@example.org", Role::Reader, exp_in(&h, 91 * 86_400)),
        ("x@example.org", Role::Reader, 1),
    ] {
        let mut t = sp.clone();
        let e = t.invite([1; 16], email, role, exp, &a);
        keyring(&h, &s, vec![e])
            .await
            .expect(400, "invalid_request");
    }

    let short = [0x21; 16];
    let e = sp.invite(short, "bob@example.org", Role::Reader, exp_in(&h, 120), &a);
    keyring(&h, &s, vec![e]).await.ok();
    // The id is instance-wide (SI-29): another space cannot reuse it.
    let mut other = create(&h, &a, &s).await;
    let dup = other.invite(short, "z@example.org", Role::Reader, exp_in(&h, 600), &a);
    keyring(&h, &s, vec![dup])
        .await
        .expect(400, "invalid_request");

    h.advance_secs(180);
    let bs = h.session(&b).await;
    let _ = &bs;
    let v = h
        .get(&format!("/v1/invites/{}", hex::encode(short)))
        .await
        .ok();
    assert_eq!(v["status"], "expired");
    let s = h.session(&a).await;
    h.sjson(
        &s,
        Method::POST,
        &format!(
            "/v1/spaces/{}/invites/{}/send",
            sp.hex(),
            hex::encode(short)
        ),
        &json!({}),
    )
    .await
    .expect(410, "invite_expired");
    h.scbor(
        &bs,
        &format!("/v1/invites/{}/accept", hex::encode(short)),
        acceptance(&b, sp.id, short),
    )
    .await
    .expect(410, "invite_expired");

    // Cancel.
    let c = [0x22; 16];
    let e = sp.invite(c, "bob@example.org", Role::Reader, exp_in(&h, 3600), &a);
    keyring(&h, &s, vec![e]).await.ok();
    let e = sp.cancel_invite(c, &a);
    keyring(&h, &s, vec![e]).await.ok();
    let v = h.get(&format!("/v1/invites/{}", hex::encode(c))).await.ok();
    assert_eq!(v["status"], "cancelled");
    h.scbor(
        &bs,
        &format!("/v1/invites/{}/accept", hex::encode(c)),
        acceptance(&b, sp.id, c),
    )
    .await
    .expect(409, "invite_used");
    // Cancelling again is invalid.
    let e = sp.peek_entry(
        fsync_proto::keyring::KeyringBody::Invite(fsync_proto::keyring::InviteBody::Cancel {
            invite_id: fsync_proto::ids::InviteId(c),
        }),
        &a,
    );
    keyring(&h, &s, vec![e])
        .await
        .expect(400, "invalid_request");

    // Invites of a deleted space are not found.
    assert_eq!(
        h.sdelete(&s, &format!("/v1/spaces/{}", sp.hex()))
            .await
            .status,
        202
    );
    h.get(&format!("/v1/invites/{}", hex::encode(c)))
        .await
        .expect(404, "not_found");
    let mine = h.sget(&bs, "/v1/me/invites").await.ok();
    assert!(mine["items"].as_array().unwrap().is_empty());
}

/// server.md S-7.12: invite sends are limited per invite (1 per 60 s) when rate limits
/// are enabled.
#[tokio::test]
async fn send_rate_limited_per_invite() {
    let h = H::start_with(fsync_server::testing::TestOptions {
        rate_limits: true,
        ..Default::default()
    })
    .await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s).await;
    let inv = [0x31; 16];
    let e = sp.invite(inv, "bob@example.org", Role::Reader, exp_in(&h, 3600), &a);
    keyring(&h, &s, vec![e]).await.ok();
    let url = format!("/v1/spaces/{}/invites/{}/send", sp.hex(), hex::encode(inv));
    assert_eq!(
        h.sjson(&s, Method::POST, &url, &json!({})).await.status,
        202
    );
    let r = h.sjson(&s, Method::POST, &url, &json!({})).await;
    r.expect(429, "rate_limited");
}
