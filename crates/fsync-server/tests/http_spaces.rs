//! Spaces, keyrings and logs over HTTP (API "Spaces, keyrings and logs"; server.md
//! S-9.2, S-9.3, S-10.5; spec 6.1, 6.3, 6.4, 6.7, 7.3-7.5, 7.9).

mod common;
mod support;

use common::{Acct, H, Sess};
use fsync_proto::ids::{self, HEAD_0, Head, MemberId};
use fsync_proto::keyring::Role;
use fsync_proto::log::log_head;
use reqwest::Method;
use serde_json::Value;
use support::*;

/// A person with a session.
async fn person(h: &H, email: &str) -> (Acct, Sess) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    (a, s)
}

/// Creates a root space owned by `a` (with `others` as genesis members) over HTTP.
async fn create(h: &H, a: &Acct, s: &Sess, others: &[(&Acct, Role)]) -> Sp {
    let (mut sp, g) = Sp::genesis(a, others);
    let e0 = sp.epoch(a, false);
    let r = h.scbor(s, "/v1/spaces", space_create(&g, &e0)).await;
    assert_eq!(r.ok()["space_id"], sp.hex());
    sp
}

async fn append(h: &H, s: &Sess, sp: &Sp, b: &[u8]) -> common::R {
    h.scbor(s, &format!("/v1/spaces/{}/log", sp.hex()), b.to_vec())
        .await
}

async fn keyring(h: &H, s: &Sess, body: Vec<u8>) -> common::R {
    h.scbor(s, "/v1/keyring", body).await
}

/// A missing log head must neither hide the rest of a device's spaces nor
/// leak the affected space to an account that is not a member.
#[tokio::test]
async fn partial_listing_preserves_cursors_and_requires_authorization() {
    use fsync_server::store::tables::space_head;
    let h = H::start().await;
    let (a, s) = person(&h, "owner@example.org").await;
    let (_, other) = person(&h, "other@example.org").await;
    let mut spaces = Vec::new();
    for _ in 0..3 {
        spaces.push(create(&h, &a, &s, &[]).await);
    }
    spaces.sort_by_key(|sp| sp.id);
    let missing = spaces[1].id;
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        space_head::T.delete(tx, &space_head::key(&missing))
    })
    .await
    .unwrap();
    h.sget(&s, "/v1/spaces").await.expect(500, "internal");
    h.sget(&s, "/v1/spaces?partial=maybe")
        .await
        .expect(400, "invalid_request");
    let first = h.sget(&s, "/v1/spaces?limit=1&partial=true").await.ok();
    assert_eq!(first["items"][0]["space_id"], spaces[0].hex());
    assert!(first.get("unavailable").is_none());
    let path = |id: &str| format!("/v1/spaces?after={id}&limit=1&partial=true");
    let middle = h
        .sget(&s, &path(first["next"].as_str().unwrap()))
        .await
        .ok();
    assert_eq!(middle["items"], serde_json::json!([]));
    assert_eq!(middle["unavailable"], serde_json::json!([spaces[1].hex()]));
    assert_eq!(middle["next"], spaces[1].hex());
    let last = h
        .sget(&s, &path(middle["next"].as_str().unwrap()))
        .await
        .ok();
    assert_eq!(last["items"][0]["space_id"], spaces[2].hex());
    assert!(last.get("next").is_none());
    for (session, path) in [
        (&other, "/v1/spaces?partial=true"),
        (&s, "/v1/spaces?namespace=org.other.app&partial=true"),
    ] {
        let page = h.sget(session, path).await.ok();
        assert_eq!(page["items"], serde_json::json!([]));
        assert!(page.get("unavailable").is_none());
    }
}

/// spec 6.1 / server.md S-10.5.1: the space id is derived from the genesis bytes, the
/// space is listed and readable, and a resend of the same two entries is idempotent.
#[tokio::test]
async fn create_space_derives_id_and_is_idempotent() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (mut sp, g) = Sp::genesis(&a, &[]);
    let e0 = sp.epoch(&a, false);
    let body = space_create(&g, &e0);
    let r = h.scbor(&s, "/v1/spaces", body.clone()).await;
    assert_eq!(
        r.ok()["space_id"],
        hex::encode(ids::space_id_of_bytes(&g).0)
    );
    let r = h.scbor(&s, "/v1/spaces", body).await;
    assert_eq!(r.ok()["space_id"], sp.hex());

    let v = h.sget(&s, &format!("/v1/spaces/{}", sp.hex())).await.ok();
    assert_eq!(v["namespace"], NS);
    assert_eq!(v["owner"], a.hex());
    assert_eq!(v["role"], "owner");
    assert_eq!(v["checkpointer"], true);
    assert_eq!(v["seq"], 0);
    assert_eq!(v["head"], hex::encode([0u8; 32]));
    assert_eq!(v["keyring_n"], 1);
    assert_eq!(v["keyring_hash"], hex::encode(sp.hash));
    assert_eq!(v["oldest_seq"], 1);
    assert_eq!(v["region"], "default");
    assert_eq!(v["parent"], Value::Null);

    let list = h.sget(&s, "/v1/spaces").await.ok();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["space_id"], sp.hex());
    let list = h.sget(&s, "/v1/spaces?namespace=org.other.app").await.ok();
    assert!(list["items"].as_array().unwrap().is_empty());

    // The keyring is served byte for byte.
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/keyring", sp.hex()))
        .await;
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/cbor-seq")
    );
    assert_eq!(split_seq(&r.body), sp.entries);
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/keyring?after=0", sp.hex()))
        .await;
    assert_eq!(split_seq(&r.body), vec![sp.entries[1].clone()]);
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/keyring?after=7", sp.hex()))
        .await;
    assert!(r.body.is_empty());
}

/// server.md S-10.5.1 errors: parent via POST /v1/spaces, a genesis owned by someone else,
/// malformed and tampered bodies, wrong media type, unknown region, epoch 0 missing.
#[tokio::test]
async fn create_space_errors() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, _sb) = person(&h, "bob@example.org").await;
    let (mut sp, g) = Sp::genesis(&a, &[]);
    let e0 = sp.epoch(&a, false);
    let body = space_create(&g, &e0);

    // Wrong media type, truncated and trailing bytes.
    h.sreq(
        &s,
        Method::POST,
        "/v1/spaces",
        body.clone(),
        Some("application/json"),
    )
    .await
    .expect(400, "invalid_request");
    h.scbor(&s, "/v1/spaces", body[..body.len() - 3].to_vec())
        .await
        .expect(400, "invalid_request");
    let mut long = body.clone();
    long.push(0);
    h.scbor(&s, "/v1/spaces", long)
        .await
        .expect(400, "invalid_request");
    h.scbor(&s, "/v1/spaces?region=mars", body.clone())
        .await
        .expect(400, "invalid_request");
    // A tampered genesis signature.
    let mut bad = g.clone();
    let l = bad.len();
    // The signature sits early in the map ("n", "sig"); flip a byte inside the body bytes
    // instead: changing any byte invalidates canonical form or the signature.
    bad[l - 20] ^= 0x01;
    let r = h.scbor(&s, "/v1/spaces", space_create(&bad, &e0)).await;
    assert!(r.status == 400 || r.status == 401, "{}", r.status);

    // Genesis by bob that names alice as owner: signed by a non-member → not_admin.
    let (mut sp2, _) = Sp::genesis(&a, &[]);
    let g2 = {
        use fsync_proto::codec::{Bytes as CB, Encode};
        use fsync_proto::ids::{AccountId, DeviceId, Hash32, SpaceId};
        use fsync_proto::keyring::{GenesisBody, KeyringBody, KeyringEntry};
        let gb = GenesisBody {
            confidentiality: fsync_proto::Confidentiality::E2ee,
            parent: None,
            members: vec![record(&a, Role::Owner, false)],
            min_suite: 1,
            namespace: NS.into(),
            mount_public: kem_public(),
        };
        let mut e = KeyringEntry {
            n: 0,
            sig: CB::default(),
            body: KeyringBody::Genesis(gb),
            prev: Hash32::default(),
            suite: 1,
            log_seq: 0,
            log_head: HEAD_0,
            space_id: SpaceId::default(),
            device_id: DeviceId(b.dev.id),
            account_id: AccountId(b.id),
        };
        e.sign(&b.dev.sig).unwrap();
        e.to_cbor()
    };
    sp2.id = ids::space_id_of_bytes(&g2).0;
    sp2.entries = vec![g2.clone()];
    sp2.hash = ids::keyring_entry_hash(&g2).0;
    let e02 = sp2.epoch(&a, false);
    let r = h.scbor(&s, "/v1/spaces", space_create(&g2, &e02)).await;
    // The entry's signer must be the session account (S-9.3 step 6.1).
    r.expect(401, "unauthorized");

    // A space created by alice whose owner is bob → not_admin.
    let (mut sp3, g3) = Sp::genesis(&b, &[(&a, Role::Admin)]);
    let _ = &mut sp3;
    let g3 = {
        use fsync_proto::codec::Encode;
        let mut e: fsync_proto::keyring::KeyringEntry = fsync_proto::from_slice(&g3).unwrap();
        e.account_id = fsync_proto::ids::AccountId(a.id);
        e.device_id = fsync_proto::ids::DeviceId(a.dev.id);
        e.sign(&a.dev.sig).unwrap();
        e.to_cbor()
    };
    sp3.id = ids::space_id_of_bytes(&g3).0;
    sp3.entries = vec![g3.clone()];
    sp3.hash = ids::keyring_entry_hash(&g3).0;
    let e03 = sp3.epoch(&a, false);
    h.scbor(&s, "/v1/spaces", space_create(&g3, &e03))
        .await
        .expect(403, "not_admin");

    // Epoch 0 that is not epoch 0 (epoch 1) → invalid_request.
    let (mut sp4, g4) = Sp::genesis(&a, &[]);
    sp4.epoch = Some(0);
    let e1 = sp4.epoch(&a, false);
    h.scbor(&s, "/v1/spaces", space_create(&g4, &e1))
        .await
        .expect(400, "invalid_request");

    // Nothing above created a space.
    let list = h.sget(&s, "/v1/spaces").await.ok();
    assert!(list["items"].as_array().unwrap().is_empty());
    let _ = sp;
}

/// server.md S-9.5.4 / S-10.5.1: `POST /v1/spaces` rejects with `quota_exceeded` when
/// the owner is over quota.
#[tokio::test]
async fn create_space_over_quota() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    h.srv.set_account_quota(a.id, 0).await;
    let (mut sp, g) = Sp::genesis(&a, &[]);
    let e0 = sp.epoch(&a, false);
    h.scbor(&s, "/v1/spaces", space_create(&g, &e0))
        .await
        .expect(403, "quota_exceeded");
}

/// spec 6.4 steps 1-5 / server.md S-9.2: seq and head chain, idempotent replay (SI-16),
/// `bad_device_seq`, `stale_keyring`, epoch, seen checks, size limit, signer checks.
#[tokio::test]
async fn log_append_commit_rules() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();

    let b1 = sp.batch(&a, vec![tree_op(1, e)]);
    let v = append(&h, &s, &sp, &b1).await.ok();
    let head1 = log_head(&HEAD_0, &b1);
    assert_eq!(v["seq"], 1);
    assert_eq!(v["head"], hex::encode(head1.0));
    sp.committed(&b1);
    // spec 6.4 / SI-16: a byte-identical resend returns the original position.
    let v = append(&h, &s, &sp, &b1).await.ok();
    assert_eq!(v["seq"], 1);

    // spec 6.4 step 3: device_seq must continue (skip one → bad_device_seq, seq = last).
    let skip = sp.batch_with(&a, 3, sp.len(), (sp.seq, sp.head), vec![tree_op(1, e)]);
    let r = append(&h, &s, &sp, &skip).await;
    r.expect(409, "bad_device_seq");
    assert_eq!(r.json()["seq"], 1);
    // A different batch with an already used device_seq → bad_device_seq.
    let reuse = sp.batch_with(&a, 1, sp.len(), (sp.seq, sp.head), vec![tree_op(2, e)]);
    append(&h, &s, &sp, &reuse)
        .await
        .expect(409, "bad_device_seq");

    // spec 6.4 step 2: keyring_len must be the current length.
    let stale = sp.batch_with(&a, 2, 1, (sp.seq, sp.head), vec![tree_op(1, e)]);
    let r = append(&h, &s, &sp, &stale).await;
    // keyring_len 1 is below the batch minimum of 2 (L1) → invalid_request.
    r.expect(400, "invalid_request");
    // A keyring that advanced: add an invite entry, then sign against the old length.
    let inv = sp.invite(
        [5; 16],
        "x@example.org",
        Role::Reader,
        (h.now_ms() / 1000) as u64 + 3600,
        &a,
    );
    keyring(&h, &s, keyring_append(vec![inv], vec![], vec![], None))
        .await
        .ok();
    let old = sp.batch_with(&a, 2, sp.len() - 1, (sp.seq, sp.head), vec![tree_op(1, e)]);
    let r = append(&h, &s, &sp, &old).await;
    r.expect(409, "stale_keyring");
    assert_eq!(r.json()["keyring_n"], sp.len());
    // Ahead of the keyring → invalid_request.
    let ahead = sp.batch_with(&a, 2, sp.len() + 1, (sp.seq, sp.head), vec![tree_op(1, e)]);
    append(&h, &s, &sp, &ahead)
        .await
        .expect(400, "invalid_request");

    // spec 4.4: every op uses the newest epoch.
    let wrong_epoch = sp.batch_with(&a, 2, sp.len(), (sp.seq, sp.head), vec![tree_op(1, e + 1)]);
    append(&h, &s, &sp, &wrong_epoch)
        .await
        .expect(400, "invalid_request");

    // server.md S-9.2 step 10: seen_seq beyond the head, or a wrong seen_head.
    let beyond = sp.batch_with(&a, 2, sp.len(), (5, [1; 32]), vec![tree_op(1, e)]);
    append(&h, &s, &sp, &beyond)
        .await
        .expect(400, "invalid_request");
    let wrong_head = sp.batch_with(&a, 2, sp.len(), (1, [1; 32]), vec![tree_op(1, e)]);
    append(&h, &s, &sp, &wrong_head)
        .await
        .expect(400, "invalid_request");

    // spec 6.3: at most 1 MiB.
    let big = sp.batch_with(
        &a,
        2,
        sp.len(),
        (sp.seq, sp.head),
        vec![big_tree_op(1, e, 1 << 20)],
    );
    append(&h, &s, &sp, &big)
        .await
        .expect(413, "batch_too_large");

    // Tampered: a flipped byte in the ciphertext breaks the Merkle root (L1).
    let good = sp.batch_with(&a, 2, sp.len(), (sp.seq, sp.head), vec![tree_op(1, e)]);
    let mut t = good.clone();
    let pos = t
        .windows(4)
        .position(|w| w == [0x42, 0x42, 0x42, 0x42])
        .unwrap();
    t[pos] ^= 1;
    append(&h, &s, &sp, &t).await.expect(400, "invalid_request");
    // The path names another space.
    let r = h
        .scbor(
            &s,
            &format!("/v1/spaces/{}/log", hex::encode([3u8; 16])),
            good.clone(),
        )
        .await;
    r.expect(400, "invalid_request");
    // Media type.
    h.sreq(
        &s,
        Method::POST,
        &format!("/v1/spaces/{}/log", sp.hex()),
        good.clone(),
        Some("application/octet-stream"),
    )
    .await
    .expect(400, "invalid_request");

    // The good batch commits at seq 2 with the chained head.
    let v = append(&h, &s, &sp, &good).await.ok();
    assert_eq!(v["seq"], 2);
    let head2 = log_head(&head1, &good);
    assert_eq!(v["head"], hex::encode(head2.0));
}

/// spec 6.4 step 2, 6.5 step 3 / server.md S-8: readers cannot append, strangers are not
/// members, and another account's batch is refused.
#[tokio::test]
async fn log_append_roles() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (r_acct, rs) = person(&h, "reader@example.org").await;
    let (x, xs) = person(&h, "stranger@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&r_acct, Role::Reader)]).await;
    let e = sp.cur_epoch();
    let b = sp.batch(&r_acct, vec![tree_op(1, e)]);
    append(&h, &rs, &sp, &b).await.expect(403, "not_writer");
    let b = sp.batch(&x, vec![tree_op(1, e)]);
    append(&h, &xs, &sp, &b).await.expect(403, "not_member");
    // alice's batch uploaded by the reader's session → unauthorized (SI-42).
    let b = sp.batch(&a, vec![tree_op(1, e)]);
    append(&h, &rs, &sp, &b).await.expect(401, "unauthorized");
    // A space that does not exist.
    let mut ghost = sp.clone();
    ghost.id = [9; 16];
    let gb = ghost.batch(&a, vec![tree_op(1, e)]);
    append(&h, &s, &ghost, &gb).await.expect(404, "not_found");
    let _ = b;
    // The reader can read.
    h.sget(&rs, &format!("/v1/spaces/{}", sp.hex())).await.ok();
    h.sget(&xs, &format!("/v1/spaces/{}", sp.hex()))
        .await
        .expect(403, "not_member");
}

/// server.md S-10.5.6: records after `after`, `limit`, `seq_truncated`-free range checks,
/// and the long poll returning when a batch commits.
#[tokio::test]
async fn log_read_and_long_poll() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();
    let mut batches = Vec::new();
    for i in 0..3u8 {
        let b = sp.batch(&a, vec![tree_op(i + 1, e)]);
        append(&h, &s, &sp, &b).await.ok();
        sp.committed(&b);
        batches.push(b);
    }
    let r = h.sget(&s, &format!("/v1/spaces/{}/log", sp.hex())).await;
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/cbor-seq")
    );
    let recs = split_seq(&r.body);
    assert_eq!(recs.len(), 3);
    let (seq, head, b) = fsync_proto::log::split_log_record(&recs[2]).unwrap();
    assert_eq!((seq, head.0, b), (3, sp.head, batches[2].as_slice()));
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/log?after=1&limit=1", sp.hex()))
        .await;
    let recs = split_seq(&r.body);
    assert_eq!(recs.len(), 1);
    assert_eq!(fsync_proto::log::split_log_record(&recs[0]).unwrap().0, 2);
    for bad in ["after=4", "limit=0", "limit=10001", "wait=31", "after=-1"] {
        h.sget(&s, &format!("/v1/spaces/{}/log?{bad}", sp.hex()))
            .await
            .expect(400, "invalid_request");
    }
    // Long poll: nothing after 3 yet; a commit wakes it.
    let url = format!("/v1/spaces/{}/log?after=3&wait=10", sp.hex());
    let rb = h.signed_at(&s, Method::GET, &url, Vec::new(), None, h.ts());
    let t0 = std::time::Instant::now();
    let poll = tokio::spawn(async move { rb.send().await.unwrap().bytes().await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let b4 = sp.batch(&a, vec![tree_op(9, e)]);
    append(&h, &s, &sp, &b4).await.ok();
    let body = poll.await.unwrap();
    assert!(t0.elapsed() < std::time::Duration::from_secs(8));
    let recs = split_seq(&body);
    assert_eq!(recs.len(), 1);
    assert_eq!(
        fsync_proto::log::split_log_record(&recs[0]).unwrap().2,
        b4.as_slice()
    );
    // A long poll that times out returns an empty sequence.
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/log?after=4&wait=1", sp.hex()))
        .await;
    assert_eq!(r.status, 200);
    assert!(r.body.is_empty());
}

#[tokio::test]
async fn shutdown_answers_a_long_poll_like_an_expired_wait() {
    let h = H::start().await;
    let (a, s) = person(&h, "restart@example.org").await;
    let sp = create(&h, &a, &s, &[]).await;
    let url = format!("/v1/spaces/{}/log?after=0&wait=30", sp.hex());
    let rb = h.signed_at(&s, Method::GET, &url, Vec::new(), None, h.ts());
    let poll = tokio::spawn(async move { rb.send().await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!poll.is_finished());
    let start = std::time::Instant::now();
    h.srv.shutdown().await;
    let reply = poll.await.unwrap();
    assert_eq!(reply.status(), 200);
    assert!(reply.bytes().await.unwrap().is_empty());
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn long_poll_rechecks_a_revoked_session_before_delivering_new_data() {
    use fsync_server::store::{run_read, tables::position};
    let h = H::start().await;
    let (a, s) = person(&h, "poll@example.org").await;
    let sender = h.session(&a).await;
    let mut sp = create(&h, &a, &sender, &[]).await;
    let url = format!("/v1/spaces/{}/log?after=0&wait=10", sp.hex());
    let rb = h.signed_at(&s, Method::GET, &url, Vec::new(), None, h.ts());
    let poll = tokio::spawn(async move { rb.send().await.unwrap() });
    // Wait until the original request has committed its position.
    let db = h.srv.server().state().meta.clone();
    let (sid, device) = (sp.id, a.dev.id);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !run_read(db.clone(), move |tx| {
            position::T.exists(tx, &position::key(&sid, &device))
        })
        .await
        .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(h.sdelete(&s, "/v1/sessions/current").await.status, 204);
    let b = sp.batch(&a, vec![tree_op(8, sp.cur_epoch())]);
    append(&h, &sender, &sp, &b).await.ok();
    assert_eq!(poll.await.unwrap().status(), 401);
}

/// spec 7.5 / server.md S-10.5.8, SI-24: an admin takes a 5-second lease; other devices'
/// appends get `lease_held` with `retry_after`; the holder appends; no renewal; it expires.
#[tokio::test]
async fn lease_blocks_other_writers() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (w, ws) = person(&h, "writer@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&w, Role::Writer)]).await;
    let e = sp.cur_epoch();
    let url = format!("/v1/spaces/{}/lease", sp.hex());
    h.sreq(&ws, Method::POST, &url, Vec::new(), None)
        .await
        .expect(403, "not_admin");
    let v = h.sreq(&s, Method::POST, &url, Vec::new(), None).await.ok();
    assert!(v["lease_id"].as_str().unwrap().starts_with("l_"));
    let r = h.sreq(&s, Method::POST, &url, Vec::new(), None).await;
    r.expect(409, "lease_held");
    assert!(r.header("retry-after").is_some());
    let bw = sp.batch(&w, vec![tree_op(1, e)]);
    let r = append(&h, &ws, &sp, &bw).await;
    r.expect(409, "lease_held");
    let ra = r.json()["retry_after"].as_u64().unwrap();
    assert!((1..=5).contains(&ra));
    let ba = sp.batch(&a, vec![tree_op(2, e)]);
    append(&h, &s, &sp, &ba).await.ok();
    h.advance_secs(6);
    append(&h, &ws, &sp, &bw).await.ok();
}

/// spec 6.7 / server.md S-9.3.1 `checkpoint`, S-9.2 step 12, S-10.5.9: a checkpoint needs a
/// retained (seq, head) and a complete manifest; an objection op is listed.
#[tokio::test]
async fn checkpoints_and_objections() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();
    let b1 = sp.batch(&a, vec![tree_op(1, e)]);
    append(&h, &s, &sp, &b1).await.ok();
    sp.committed(&b1);
    let (m, eh) = register_manifest(&h, &a, &sp).await;
    // A wrong head → invalid_request; an unknown manifest → missing_chunk.
    let bad = sp.peek_entry(
        fsync_proto::keyring::KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: 1,
            head: Head([1; 32]),
            edges_hash: fsync_proto::ids::EdgesHash(eh),
            state_hash: fsync_proto::ids::Hash32([7; 32]),
            manifest_id: fsync_proto::ids::ManifestId(m),
        }),
        &a,
    );
    keyring(&h, &s, keyring_append(vec![bad], vec![], vec![], None))
        .await
        .expect(400, "invalid_request");
    let unknown = sp.peek_entry(
        fsync_proto::keyring::KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: 1,
            head: Head(sp.head),
            edges_hash: fsync_proto::ids::EdgesHash(eh),
            state_hash: fsync_proto::ids::Hash32([7; 32]),
            manifest_id: fsync_proto::ids::ManifestId([0xee; 32]),
        }),
        &a,
    );
    keyring(&h, &s, keyring_append(vec![unknown], vec![], vec![], None))
        .await
        .expect(422, "missing_chunk");
    let wrong_edges = sp.peek_entry(
        fsync_proto::keyring::KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: 1,
            head: Head(sp.head),
            edges_hash: fsync_proto::ids::EdgesHash([0; 32]),
            state_hash: fsync_proto::ids::Hash32([7; 32]),
            manifest_id: fsync_proto::ids::ManifestId(m),
        }),
        &a,
    );
    keyring(
        &h,
        &s,
        keyring_append(vec![wrong_edges], vec![], vec![], None),
    )
    .await
    .expect(400, "invalid_request");

    let head = sp.head;
    let ck = sp.checkpoint(1, head, m, eh, &a);
    let ckn = sp.len() - 1;
    keyring(&h, &s, keyring_append(vec![ck], vec![], vec![], None))
        .await
        .ok();
    let v = h
        .sget(&s, &format!("/v1/spaces/{}/checkpoints", sp.hex()))
        .await
        .ok();
    assert_eq!(v["oldest_seq"], 1);
    let c = &v["checkpoints"][0];
    assert_eq!(c["keyring_n"], ckn);
    assert_eq!(c["seq"], 1);
    assert_eq!(c["head"], hex::encode(head));
    assert_eq!(c["manifest_id"], hex::encode(m));
    assert!(c["objections"].as_array().unwrap().is_empty());

    // An objection naming the checkpoint.
    let ob = sp.batch(&a, vec![objection_op(ckn, sp.cur_epoch())]);
    let v2 = append(&h, &s, &sp, &ob).await.ok();
    let v = h
        .sget(&s, &format!("/v1/spaces/{}/checkpoints", sp.hex()))
        .await
        .ok();
    let obj = &v["checkpoints"][0]["objections"][0];
    assert_eq!(obj["seq"], v2["seq"]);
    assert_eq!(obj["account_id"], a.hex());
}

/// Registers a complete, edge-less manifest owned by `a` through `sp` directly in the
/// store (the storage calls are the storage component's; their rows are the S-4.4
/// contract): returns `(manifest_id, edges_hash)`.
pub async fn register_manifest(h: &H, a: &Acct, sp: &Sp) -> ([u8; 32], [u8; 32]) {
    use fsync_server::store::tables::{self, MStateRow};
    let m: [u8; 32] = common::rand32();
    let eh = ids::edges_hash(&[]).0;
    let owner = a.id;
    let space = sp.id;
    let now = h.now_ms();
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        tables::mstate::T.put(
            tx,
            &tables::mstate::key(&owner, &m),
            &MStateRow {
                edges_hash: eh,
                received: 0,
                complete: true,
                live: false,
                space_id: space,
                created_ms: now,
            },
        )?;
        tables::manifest_space::T.put(
            tx,
            &tables::manifest_space::key(&owner, &m, &space),
            &tables::Empty {},
        )?;
        Ok::<_, fsync_server::ApiError>(())
    })
    .await
    .unwrap();
    (m, eh)
}

/// spec 7.3 / server.md S-9.3: who may sign (`not_admin`), `prev`/`n` (`stale_keyring`),
/// anchors and `expect` (`head_conflict`), replay, and partial replay.
#[tokio::test]
async fn keyring_append_checks() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (w, ws) = person(&h, "writer@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&w, Role::Writer)]).await;
    let exp = (h.now_ms() / 1000) as u64 + 86_400;

    // A writer may not sign keyring entries.
    let mut w_sp = sp.clone();
    let by_writer = w_sp.invite([1; 16], "x@example.org", Role::Reader, exp, &w);
    keyring(
        &h,
        &ws,
        keyring_append(vec![by_writer], vec![], vec![], None),
    )
    .await
    .expect(403, "not_admin");

    // Wrong prev / n.
    let mut stale = sp.clone();
    stale.hash = [9; 32];
    let e = stale.invite([1; 16], "x@example.org", Role::Reader, exp, &a);
    let r = keyring(&h, &s, keyring_append(vec![e], vec![], vec![], None)).await;
    r.expect(409, "stale_keyring");
    assert_eq!(r.json()["keyring_n"], sp.len());

    // A log anchor that is not the current head (SI-46).
    let mut anchored = sp.clone();
    anchored.seq = 0;
    anchored.head = [3; 32];
    // log_seq 0 with a non-zero head is L1-invalid; use a future seq instead.
    anchored.seq = 4;
    let e = anchored.invite([1; 16], "x@example.org", Role::Reader, exp, &a);
    keyring(&h, &s, keyring_append(vec![e], vec![], vec![], None))
        .await
        .expect(409, "head_conflict");

    // expect: a head the space no longer has.
    let e1 = sp.peek_entry(
        fsync_proto::keyring::KeyringBody::Invite(fsync_proto::keyring::InviteBody::Create(
            fsync_proto::keyring::InviteCreate {
                role: Role::Reader,
                email: "x@example.org".into(),
                secret: None,
                expires: exp,
                invite_id: fsync_proto::ids::InviteId([1; 16]),
                with_history: true,
            },
        )),
        &a,
    );
    let r = keyring(
        &h,
        &s,
        keyring_append(vec![e1.clone()], vec![], vec![(sp.id, [5; 32])], None),
    )
    .await;
    r.expect(409, "head_conflict");
    assert_eq!(r.json()["seq"], 0);

    // Malformed bodies.
    keyring(&h, &s, vec![0xa0])
        .await
        .expect(400, "invalid_request");
    keyring(&h, &s, keyring_append(vec![], vec![], vec![], None))
        .await
        .expect(400, "invalid_request");

    // Success, then a replay returns the same response; a request that repeats part of
    // it is stale.
    let body = keyring_append(vec![e1.clone()], vec![], vec![(sp.id, [0; 32])], None);
    let v1 = keyring(&h, &s, body.clone()).await.ok();
    sp.accept_entry(&e1);
    assert_eq!(v1["spaces"][0]["space_id"], sp.hex());
    assert_eq!(v1["spaces"][0]["keyring_n"], sp.len() - 1);
    assert_eq!(v1["spaces"][0]["keyring_hash"], hex::encode(sp.hash));
    let v2 = keyring(&h, &s, body).await.ok();
    assert_eq!(v1, v2);
    let e2 = sp.peek_entry(
        fsync_proto::keyring::KeyringBody::Invite(fsync_proto::keyring::InviteBody::Cancel {
            invite_id: fsync_proto::ids::InviteId([1; 16]),
        }),
        &a,
    );
    keyring(&h, &s, keyring_append(vec![e1, e2], vec![], vec![], None))
        .await
        .expect(409, "stale_keyring");
}

/// spec 7.3 "A member removal MUST commit in the same transaction as an epoch entry" /
/// server.md S-9.3 step 8 (K4): a removal alone is rejected; with its epoch it commits and
/// the removed member loses access.
#[tokio::test]
async fn removal_needs_epoch_in_same_request() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (w, ws) = person(&h, "writer@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&w, Role::Writer)]).await;
    let mut alone = sp.clone();
    let rm = alone.remove_member(MemberId(w.id), &a);
    keyring(
        &h,
        &s,
        keyring_append(vec![rm.clone()], vec![], vec![], None),
    )
    .await
    .expect(400, "invalid_request");
    // Removal followed by an epoch without a new mount key → invalid (K4).
    let mut no_mount = sp.clone();
    let rm2 = no_mount.remove_member(MemberId(w.id), &a);
    let ep = no_mount.epoch(&a, false);
    keyring(&h, &s, keyring_append(vec![rm2, ep], vec![], vec![], None))
        .await
        .expect(400, "invalid_request");
    let rm = sp.remove_member(MemberId(w.id), &a);
    let ep = sp.epoch(&a, true);
    keyring(&h, &s, keyring_append(vec![rm, ep], vec![], vec![], None))
        .await
        .ok();
    h.sget(&ws, &format!("/v1/spaces/{}", sp.hex()))
        .await
        .expect(403, "not_member");
    // The owner cannot be removed.
    let mut own = sp.clone();
    let rm = own.remove_member(MemberId(a.id), &a);
    let ep = own.epoch(&a, true);
    keyring(&h, &s, keyring_append(vec![rm, ep], vec![], vec![], None))
        .await
        .expect(400, "invalid_request");
}

/// spec 7.9 / server.md S-9.3.1 `member` add machine: the machine must be registered in
/// the signer's chain; with an expiry its reads stop after it.
#[tokio::test]
async fn machine_members() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let (mut b, bs) = person(&h, "bob@example.org").await;
    let m = h.create_machine(&mut b, &bs).await;
    let mut sp = create(&h, &a, &s, &[]).await;
    // Registered by bob, added by alice → invalid_request.
    let mut sp2 = sp.clone();
    let add = sp2.add_member(record(&m, Role::Writer, false), &a, None);
    let ep = sp2.epoch(&a, false);
    let _ = ep;
    keyring(&h, &s, keyring_append(vec![add], vec![], vec![], None))
        .await
        .expect(400, "invalid_request");
    // Alice registers her own machine.
    let m2 = h.create_machine(&mut a, &s).await;
    let mut rec = record(&m2, Role::Writer, false);
    rec.expires = Some((h.now_ms() / 1000) as u64 + 3600);
    let add = sp.add_member(rec, &a, None);
    keyring(&h, &s, keyring_append(vec![add], vec![], vec![], None))
        .await
        .ok();
    let ms = h.session_for(&m2.id, &m2.dev, None).await;
    h.sget(&ms, &format!("/v1/spaces/{}", sp.hex())).await.ok();
    let e = sp.cur_epoch();
    let b1 = sp.batch(&m2, vec![tree_op(1, e)]);
    append(&h, &ms, &sp, &b1).await.ok();
    // After the expiry the machine's reads and batches are rejected (spec 7.9).
    h.advance_secs(3700);
    let ms = h.session_for(&m2.id, &m2.dev, None).await;
    h.sget(&ms, &format!("/v1/spaces/{}", sp.hex()))
        .await
        .expect(403, "not_member");
    let b2 = sp.batch(&m2, vec![tree_op(2, e)]);
    append(&h, &ms, &sp, &b2).await.expect(403, "not_member");
}

/// spec 7.5, 7.4 step 5 / server.md S-9.3.1 genesis with parent, S-9.3.2: a mounted
/// space copies the parent's members; a membership change that omits a mounted
/// descendant is rejected; with the inherited copy it commits.
#[tokio::test]
async fn mounted_spaces_and_propagation() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let mut p = create(&h, &a, &s, &[]).await;
    // Promotion: genesis', epoch 0', checkpoint' (seq 0) in one request.
    let (m, eh) = register_manifest(&h, &a, &p).await;
    let (mut c, g) = p.child_genesis(&a, &a);
    let e0 = c.epoch(&a, false);
    let ck = c.checkpoint(0, [0; 32], m, eh, &a);
    // A mounted genesis through POST /v1/spaces is invalid.
    h.scbor(&s, "/v1/spaces", space_create(&g, &e0))
        .await
        .expect(400, "invalid_request");
    // A genesis without its epoch 0 in the same request is invalid.
    keyring(
        &h,
        &s,
        keyring_append(vec![g.clone()], vec![], vec![], None),
    )
    .await
    .expect(400, "invalid_request");
    let v = keyring(
        &h,
        &s,
        keyring_append(vec![g, e0, ck], vec![], vec![(p.id, p.head)], None),
    )
    .await
    .ok();
    assert_eq!(v["spaces"][0]["space_id"], c.hex());
    assert_eq!(v["spaces"][0]["keyring_n"], 2);
    let cv = h.sget(&s, &format!("/v1/spaces/{}", c.hex())).await.ok();
    assert_eq!(cv["parent"], p.hex());
    assert_eq!(cv["role"], "owner");

    // Adding bob to the parent without the inherited copy in the child → invalid.
    let mut p2 = p.clone();
    let add = p2.add_member(record(&b, Role::Writer, false), &a, None);
    let r = keyring(
        &h,
        &s,
        keyring_append(vec![add.clone()], vec![], vec![], None),
    )
    .await;
    r.expect(400, "invalid_request");
    // An inherited add without the parent change → invalid.
    let mut c2 = c.clone();
    let iadd = c2.add_member(record(&b, Role::Writer, true), &a, None);
    keyring(
        &h,
        &s,
        keyring_append(vec![iadd.clone()], vec![], vec![], None),
    )
    .await
    .expect(400, "invalid_request");
    // Both together commit.
    keyring(
        &h,
        &s,
        keyring_append(vec![add, iadd], vec![], vec![], None),
    )
    .await
    .ok();
    p = p2;
    c = c2;
    h.sget(&bs, &format!("/v1/spaces/{}", c.hex())).await.ok();
    // A direct removal of the inherited member in the child alone is invalid.
    let mut c3 = c.clone();
    let rm = c3.remove_member(MemberId(b.id), &a);
    let ep = c3.epoch(&a, true);
    keyring(&h, &s, keyring_append(vec![rm, ep], vec![], vec![], None))
        .await
        .expect(400, "invalid_request");
    // Removing from the parent and the child (each with an epoch) commits.
    let rm_p = p.remove_member(MemberId(b.id), &a);
    let ep_p = p.epoch(&a, true);
    let rm_c = c.remove_member(MemberId(b.id), &a);
    let ep_c = c.epoch(&a, true);
    keyring(
        &h,
        &s,
        keyring_append(vec![rm_p, ep_p, rm_c, ep_c], vec![], vec![], None),
    )
    .await
    .ok();
    h.sget(&bs, &format!("/v1/spaces/{}", c.hex()))
        .await
        .expect(403, "not_member");

    // Deleting the parent deletes the child (S-9.13).
    h.sdelete(&bs, &format!("/v1/spaces/{}", p.hex()))
        .await
        .expect(403, "not_member");
    let r = h.sdelete(&s, &format!("/v1/spaces/{}", p.hex())).await;
    assert_eq!(r.status, 202);
    h.sget(&s, &format!("/v1/spaces/{}", c.hex()))
        .await
        .expect(404, "not_found");
    h.sget(&s, &format!("/v1/spaces/{}/log", p.hex()))
        .await
        .expect(404, "not_found");
}

/// server.md S-9.3.2 (note server-spaces-3): inherited access follows the nearest direct
/// grant. Removals from clients that copy them everywhere still commit. Copied roles
/// commit only when they do not exceed that grant.
#[tokio::test]
async fn overlapping_grants_follow_the_nearest() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let who = MemberId(b.id);
    let mut r = create(&h, &a, &s, &[]).await;
    let mut spaces = Vec::new();
    let mut parent = r.clone();
    for _ in 0..2 {
        let (mut child, g) = parent.child_genesis(&a, &a);
        let e0 = child.epoch(&a, false);
        keyring(&h, &s, keyring_append(vec![g, e0], vec![], vec![], None))
            .await
            .ok();
        spaces.push(child.clone());
        parent = child;
    }
    let mut d = spaces.pop().unwrap();
    let mut c = spaces.pop().unwrap();
    let send = |entries| keyring(&h, &s, keyring_append(entries, vec![], vec![], None));
    let add_c = c.add_member(record(&b, Role::Writer, false), &a, None);
    let add_d = d.add_member(record(&b, Role::Writer, true), &a, None);
    send(vec![add_c, add_d]).await.ok();
    let add_r = r.add_member(record(&b, Role::Reader, false), &a, None);
    send(vec![add_r]).await.ok();

    // An older client copies the role into D. More than C grants is refused.
    let (mut r2, mut d2) = (r.clone(), d.clone());
    let up_r = r2.change_member(record(&b, Role::Admin, false), &a);
    let up_d = d2.change_member(record(&b, Role::Admin, true), &a);
    send(vec![up_r.clone(), up_d])
        .await
        .expect(400, "invalid_request");
    // Without the copy it commits, and D keeps the role C grants.
    send(vec![up_r]).await.ok();
    r = r2;
    let role = async |sp: &Sp| {
        let v = h.sget(&bs, &format!("/v1/spaces/{}", sp.hex())).await.ok();
        v["role"].as_str().unwrap().to_owned()
    };
    assert_eq!(role(&r).await, "admin");
    assert_eq!(role(&d).await, "writer");
    // A lower role copied by an older client takes nothing extra, and a change higher up
    // may set D back to what C grants. Alone, neither is a valid change of D.
    let down_r = r.change_member(record(&b, Role::Reader, false), &a);
    let down_d = d.change_member(record(&b, Role::Reader, true), &a);
    send(vec![down_r, down_d]).await.ok();
    assert_eq!(role(&d).await, "reader");
    let mut d3 = d.clone();
    let fix = d3.change_member(record(&b, Role::Writer, true), &a);
    send(vec![fix.clone()]).await.expect(400, "invalid_request");
    let again = r.change_member(record(&b, Role::Reader, false), &a);
    send(vec![again, fix]).await.ok();
    d = d3;
    assert_eq!(role(&d).await, "writer");

    // Removing the higher grant leaves C and D. An older client's removal from D commits.
    let rm = vec![r.remove_member(who, &a), r.epoch(&a, true)];
    send(rm).await.ok();
    h.sget(&bs, &format!("/v1/spaces/{}", r.hex()))
        .await
        .expect(403, "not_member");
    assert_eq!(role(&d).await, "writer");
    let add_r = r.add_member(record(&b, Role::Reader, false), &a, None);
    send(vec![add_r]).await.ok();
    let rm = vec![
        r.remove_member(who, &a),
        r.epoch(&a, true),
        d.remove_member(who, &a),
        d.epoch(&a, true),
    ];
    send(rm).await.ok();
    assert_eq!(role(&c).await, "writer");
    h.sget(&bs, &format!("/v1/spaces/{}", d.hex()))
        .await
        .expect(403, "not_member");
    // With the copy missing, adding a higher grant restores what C grants, never more.
    let add_r = r.add_member(record(&b, Role::Admin, false), &a, None);
    let mut d4 = d.clone();
    let wide = d4.add_member(record(&b, Role::Admin, true), &a, None);
    send(vec![add_r.clone(), wide])
        .await
        .expect(400, "invalid_request");
    send(vec![add_r.clone()])
        .await
        .expect(400, "invalid_request");
    let copy = d.add_member(record(&b, Role::Writer, true), &a, None);
    send(vec![add_r, copy]).await.ok();
    assert_eq!(role(&d).await, "writer");
    // Removing the nearest grant still requires the inherited removal.
    let rm_c = vec![c.remove_member(who, &a), c.epoch(&a, true)];
    send(rm_c.clone()).await.expect(400, "invalid_request");
    let rm_d = vec![d.remove_member(who, &a), d.epoch(&a, true)];
    send([rm_c, rm_d].concat()).await.ok();
}

/// server.md S-9.3.2 (note server-spaces-3): a direct record can give way to an inherited
/// copy of the grant above it in one request. The copy has to be exact, and the record in
/// the same space has to be removed by that request.
#[tokio::test]
async fn a_direct_grant_can_fall_back_to_the_one_above() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let who = MemberId(b.id);
    let mut r = create(&h, &a, &s, &[]).await;
    let mount = async |parent: &mut Sp| {
        let (mut child, g) = parent.child_genesis(&a, &a);
        let e0 = child.epoch(&a, false);
        keyring(&h, &s, keyring_append(vec![g, e0], vec![], vec![], None))
            .await
            .ok();
        child
    };
    let mut c = mount(&mut r).await;
    let mut d = mount(&mut c).await;
    let send = |entries| keyring(&h, &s, keyring_append(entries, vec![], vec![], None));
    let add_c = c.add_member(record(&b, Role::Reader, false), &a, None);
    let add_d = d.add_member(record(&b, Role::Reader, true), &a, None);
    send(vec![add_c, add_d]).await.ok();
    let limited = |limit| fsync_proto::keyring::MemberRecord {
        byte_limit: Some(limit),
        ..record(&b, Role::Writer, true)
    };
    let wide = fsync_proto::keyring::MemberRecord {
        inherited: false,
        ..limited(5)
    };
    send(vec![r.add_member(wide, &a, None)]).await.ok();

    // Replaces the records of C and D with inherited ones.
    let swap = |c: &mut Sp, d: &mut Sp, in_c, in_d| {
        let mut out = Vec::new();
        for (sp, rec) in [(c, in_c), (d, in_d)] {
            out.push(sp.remove_member(who, &a));
            out.push(sp.epoch(&a, true));
            out.push(sp.add_member(rec, &a, None));
        }
        out
    };
    for (in_c, in_d) in [
        (limited(6), limited(6)),
        (limited(5), limited(6)),
        (record(&b, Role::Reader, true), limited(5)),
    ] {
        let (mut c, mut d) = (c.clone(), d.clone());
        send(swap(&mut c, &mut d, in_c, in_d))
            .await
            .expect(400, "invalid_request");
    }
    // Leaving C closed closes D too.
    let (mut c1, mut d1) = (c.clone(), d.clone());
    let mut entries = swap(&mut c1, &mut d1, limited(5), limited(5));
    entries.remove(2);
    send(entries).await.expect(400, "invalid_request");
    send(swap(&mut c, &mut d, limited(5), limited(5)))
        .await
        .ok();
    for sp in [&c, &d] {
        let v = h.sget(&bs, &format!("/v1/spaces/{}", sp.hex())).await.ok();
        assert_eq!(v["role"], "writer");
    }

    // Once removed, the access does not come back without a change above.
    let rm = [&mut c, &mut d].map(|sp| [sp.remove_member(who, &a), sp.epoch(&a, true)]);
    send(rm.concat()).await.expect(400, "invalid_request");
}

/// server.md S-10.5.10 / SI-37: only the owner deletes; admins get `not_admin`.
#[tokio::test]
async fn delete_space_owner_only() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let sp = create(&h, &a, &s, &[(&b, Role::Admin)]).await;
    h.sdelete(&bs, &format!("/v1/spaces/{}", sp.hex()))
        .await
        .expect(403, "not_admin");
    assert_eq!(
        h.sdelete(&s, &format!("/v1/spaces/{}", sp.hex()))
            .await
            .status,
        202
    );
    let list = h.sget(&s, "/v1/spaces").await.ok();
    assert!(list["items"].as_array().unwrap().is_empty());
}

/// server.md S-16.1: `testing::commit_batch` runs the log append path in process.
#[tokio::test]
async fn in_process_commit_batch() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let b = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
    let ack = fsync_server::testing::commit_batch(h.srv.server(), a.id, a.dev.id, &b)
        .await
        .unwrap();
    assert_eq!(ack.seq, 1);
    assert_eq!(ack.head, log_head(&HEAD_0, &b));
    // A device of another account cannot commit it.
    let e = fsync_server::testing::commit_batch(h.srv.server(), [1; 32], a.dev.id, &b)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &fsync_proto::ErrorCode::Unauthorized);
}

/// spec 6.4 step 2 / server.md S-9.2 steps 7-8 (note server-spaces-2): a writer's batch
/// signed before an admin's epoch rotation is `stale_keyring` (retryable), not
/// `invalid_request`; re-signed under the new epoch it commits.
#[tokio::test]
async fn epoch_rotation_makes_pending_batch_stale() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (w, ws) = person(&h, "writer@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&w, Role::Writer)]).await;
    let e = sp.cur_epoch();
    let pending = sp.batch_with(&w, 1, sp.len(), (sp.seq, sp.head), vec![tree_op(1, e)]);
    let ep = sp.epoch(&a, false);
    keyring(&h, &s, keyring_append(vec![ep], vec![], vec![], None))
        .await
        .ok();
    let r = append(&h, &ws, &sp, &pending).await;
    r.expect(409, "stale_keyring");
    assert_eq!(r.json()["keyring_n"], sp.len());
    let resigned = sp.batch_with(
        &w,
        1,
        sp.len(),
        (sp.seq, sp.head),
        vec![tree_op(1, sp.cur_epoch())],
    );
    assert_eq!(append(&h, &ws, &sp, &resigned).await.ok()["seq"], 1);
    // Current keyring length with an outdated epoch is still invalid_request (spec 4.4).
    let old_epoch = sp.batch_with(&w, 2, sp.len(), (0, HEAD_0.0), vec![tree_op(1, e)]);
    append(&h, &ws, &sp, &old_epoch)
        .await
        .expect(400, "invalid_request");
}

/// spec 7.4 step 5 / server.md S-9.3.2, S-9.13 (note server-spaces-2): a deleted mounted
/// child is not part of desc(T), so the parent's membership stays editable.
#[tokio::test]
async fn deleted_child_does_not_freeze_parent_membership() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let (c_acct, _) = person(&h, "carol@example.org").await;
    let mut p = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let (m, eh) = register_manifest(&h, &a, &p).await;
    let (mut c, g) = p.child_genesis(&a, &a);
    let e0 = c.epoch(&a, false);
    let ck = c.checkpoint(0, [0; 32], m, eh, &a);
    keyring(
        &h,
        &s,
        keyring_append(vec![g, e0, ck], vec![], vec![], None),
    )
    .await
    .ok();
    assert_eq!(
        h.sdelete(&s, &format!("/v1/spaces/{}", c.hex()))
            .await
            .status,
        202
    );
    // Removing bob from the parent alone commits.
    let rm = p.remove_member(MemberId(b.id), &a);
    let ep = p.epoch(&a, true);
    keyring(&h, &s, keyring_append(vec![rm, ep], vec![], vec![], None))
        .await
        .ok();
    h.sget(&bs, &format!("/v1/spaces/{}", p.hex()))
        .await
        .expect(403, "not_member");
    // So does an add.
    let add = p.add_member(record(&c_acct, Role::Reader, false), &a, None);
    keyring(&h, &s, keyring_append(vec![add], vec![], vec![], None))
        .await
        .ok();
    // The deleted child still answers not_found.
    let rm_c = c.remove_member(MemberId(b.id), &a);
    keyring(&h, &s, keyring_append(vec![rm_c], vec![], vec![], None))
        .await
        .expect(404, "not_found");
}

/// A slow transaction on a second pool holds the exact space the client
/// needs. The retry budget applies to the whole operation, not each lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a dedicated FSYNC_TEST_DATABASE_URL_FILE"]
async fn postgres_contended_space_returns_retry_after() {
    use fsync_server::{
        Config, DatabaseConfig,
        store::{MetaStore, PostgresStore, StoreError, Table},
        testing::TestOptions,
    };
    use std::time::{Duration, Instant};
    let database = DatabaseConfig {
        url_file: Some(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                .unwrap()
                .into(),
        ),
        ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
        ..Default::default()
    };
    let h = H::start_with(TestOptions {
        config: Some(Config {
            database: database.clone(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    let (account, session) = person(
        &h,
        &format!("{}@example.org", hex::encode(&common::rand32()[..8])),
    )
    .await;
    let space = create(&h, &account, &session, &[]).await;
    let path = format!("/v1/spaces/{}/log?after=0", space.hex());
    let (ready, wait) = tokio::sync::oneshot::channel();
    let (release, unlock) = std::sync::mpsc::channel();
    let holder = tokio::task::spawn_blocking(move || {
        let other = PostgresStore::open(&database).unwrap();
        let mut signal = Some(ready);
        other
            .write(&mut |tx| {
                tx.prefetch_for_update(&mut std::iter::once((Table::Space, space.id.to_vec())))?;
                signal.take().unwrap().send(()).unwrap();
                let _ = unlock.recv_timeout(Duration::from_secs(12));
                Ok::<_, StoreError>(())
            })
            .unwrap()
    });
    wait.await.unwrap();
    let start = Instant::now();
    let response = h.sget(&session, &path).await;
    let elapsed = start.elapsed();
    let _ = release.send(());
    holder.await.unwrap();
    response.expect(503, "unavailable");
    assert_eq!(response.header("Retry-After").as_deref(), Some("1"));
    assert!(
        (Duration::from_secs(3)..Duration::from_secs(8)).contains(&elapsed),
        "{elapsed:?}"
    );
    h.sget(&session, &path).await.ok();
}

/// Exercise a large mounted tree on one replica while unrelated tenants
/// fetch logs through a second pool. See docs/scale.md for the fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires dedicated FSYNC_TEST_DATABASE_URL_FILE, FSYNC_TEST_S3_* and fresh FSYNC_BENCH_OUTPUT"]
async fn mounted_tree_isolation() {
    use std::{
        fs::OpenOptions,
        io::Write,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").unwrap())
        .unwrap();
    let secs = std::env::var("FSYNC_BENCH_SECONDS")
        .unwrap_or_else(|_| "5".into())
        .parse::<u64>()
        .unwrap();
    let limit = std::env::var("FSYNC_BENCH_STALL_MS")
        .unwrap_or_else(|_| "1000".into())
        .parse::<f64>()
        .unwrap();
    let (h, other) = H::cluster_pair().await;
    let other = Arc::new(other);
    let tag = hex::encode(&common::rand32()[..8]);
    let (a, s) = person(&h, &format!("owner{tag}@example.org")).await;
    let mut parent = create(&h, &a, &s, &[]).await;
    let (manifest, hash) = register_manifest(&h, &a, &parent).await;
    let mut readers = Vec::new();
    for i in 0..8 {
        let (b, session) = person(&other, &format!("{i}{tag}@example.org")).await;
        let space = create(&other, &b, &session, &[]).await;
        readers.push((session, format!("/v1/spaces/{}/log?after=0", space.hex())));
    }
    let readers = Arc::new(readers);
    let activity = || h.srv.server().state().activity().database.unwrap();
    let mut previous = 0;
    for children in [10, 40, 200] {
        let start = Instant::now();
        let before = activity().table_writes;
        for _ in previous..children {
            let (mut child, genesis) = parent.child_genesis(&a, &a);
            let epoch = child.epoch(&a, false);
            let checkpoint = child.checkpoint(0, [0; 32], manifest, hash, &a);
            keyring(
                &h,
                &s,
                keyring_append(vec![genesis, epoch, checkpoint], vec![], vec![], None),
            )
            .await
            .ok();
        }
        let create_ms = start.elapsed().as_secs_f64() * 1000. / f64::from(children - previous);
        let create_locks = activity().table_writes - before;
        previous = children;
        for work in ["idle", "invite"] {
            let before = activity();
            let done = Arc::new(AtomicBool::new(false));
            let mut jobs = vec![];
            for i in 0..readers.len() {
                let (other, readers, done) = (other.clone(), readers.clone(), done.clone());
                jobs.push(tokio::spawn(async move {
                    let mut times = Vec::new();
                    let (session, path) = &readers[i];
                    while !done.load(Ordering::Relaxed) {
                        let start = Instant::now();
                        other.sget(session, path).await.ok();
                        times.push(start.elapsed().as_micros() as u64);
                    }
                    times
                }));
            }
            let start = Instant::now();
            let mut appends = 0;
            if work == "idle" {
                tokio::time::sleep(Duration::from_secs(secs)).await;
            } else {
                while start.elapsed() < Duration::from_secs(secs) {
                    let id = common::rand32()[..16].try_into().unwrap();
                    let expiry = (h.now_ms() / 1000 + 86400) as u64;
                    let e = parent.invite(id, "guest@example.org", Role::Reader, expiry, &a);
                    keyring(&h, &s, keyring_append(vec![e], vec![], vec![], None))
                        .await
                        .ok();
                    appends += 1;
                }
            }
            let duration = start.elapsed().as_secs_f64();
            done.store(true, Ordering::Relaxed);
            let mut times = vec![];
            for job in jobs {
                times.extend(job.await.unwrap());
            }
            times.sort_unstable();
            let ms = |p: usize| times[((times.len() - 1) * p).div_ceil(100)] as f64 / 1000.;
            let locks = activity().table_writes - before.table_writes;
            let result = serde_json::json!({
                "work":work,"children":children,"seconds":duration,"appends":appends,"table_writes":locks,
                "avg_create_ms":create_ms,"create_table_writes":create_locks,"reads":times.len(),
                "median_ms":ms(50),"p95_ms":ms(95),"p99_ms":ms(99),"worst_ms":ms(100)
            });
            println!("{result}");
            writeln!(output, "{result}").unwrap();
            if limit > 0. {
                assert_eq!(create_locks + locks, 0, "{result}");
                assert!(ms(99) < limit / 2. && ms(100) < limit, "{result}");
            }
        }
    }
    let locks = activity().table_writes;
    h.sdelete(&s, &format!("/v1/spaces/{}", parent.hex()))
        .await
        .ok();
    if limit > 0. {
        assert_eq!(activity().table_writes, locks, "delete escalated");
    }
}
