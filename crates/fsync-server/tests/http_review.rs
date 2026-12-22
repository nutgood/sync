//! Regressions of the final review (implementation note server-review-1): keyring
//! authorization (spec 14.2, S-8), parent key genuineness (encoding.md E-6.4), space
//! creation over quota (SI-33), byte-capped keyring and chain reads, unauthenticated large
//! bodies, and the enrollment `client_id` binding (spec 4.2, 14.2).

mod common;
mod support;

use common::{Acct, Dev, H, Sess};
use fsync_proto::chain::Signer;
use fsync_proto::codec::{Bytes as CBytes, Encode};
use fsync_proto::ids::{self, DeviceId};
use fsync_proto::keyring::{KeyringBody, KeyringEntry, MemberRecord, Role};
use fsync_server::store::tables;
use serde_json::json;
use support::*;

async fn person(h: &H, email: &str) -> (Acct, Sess) {
    let a = h.create_person(email).await;
    let s = h.session(&a).await;
    (a, s)
}

async fn create(h: &H, a: &Acct, s: &Sess, others: &[(&Acct, Role)]) -> Sp {
    let (mut sp, g) = Sp::genesis(a, others);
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

/// `bytes` re-signed by device `d` (same account).
fn resign(bytes: &[u8], d: &Dev) -> Vec<u8> {
    let mut e: KeyringEntry = fsync_proto::from_slice(bytes).unwrap();
    e.device_id = DeviceId(d.id);
    e.sign(&d.sig).unwrap();
    e.to_cbor()
}

async fn write<F>(h: &H, f: F)
where
    F: FnMut(&mut dyn fsync_server::WriteTx) -> Result<(), fsync_server::ApiError> + Send + 'static,
{
    fsync_server::run_write(h.srv.server().state().meta.clone(), f)
        .await
        .unwrap();
}

/// A complete, edge-less manifest owned by `a` through `sp` (store rows, S-4.4).
async fn register_manifest(h: &H, a: &Acct, sp: &Sp) -> ([u8; 32], [u8; 32]) {
    use fsync_server::store::tables::MStateRow;
    let m: [u8; 32] = common::rand32();
    let eh = ids::edges_hash(&[]).0;
    let (owner, space, now) = (a.id, sp.id, h.now_ms());
    write(h, move |tx| {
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
        Ok(())
    })
    .await;
    (m, eh)
}

/// spec 6.5 step 2 / spec 4.2 "Authority" (encoding.md note proto-3): a batch signed by a
/// device of the member's account that does not hold the membership key is refused
/// (`key_not_held`) even when a key-holding device's session pushes it, since every
/// client rejects such a batch; the key-holding device's own batch commits.
#[tokio::test]
async fn batch_signer_must_hold_membership_key() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let d2 = Dev::new();
    let e = a.entry(
        common::enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&s, &mut a, e).await.ok();
    let path = format!("/v1/spaces/{}/log", sp.hex());
    let b = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
    let mut rogue: fsync_proto::log::Batch = fsync_proto::from_slice(&b).unwrap();
    rogue.device_id = DeviceId(d2.id);
    rogue.device_seq = 1;
    rogue.sign(&d2.sig).unwrap();
    h.scbor(&s, &path, rogue.to_cbor())
        .await
        .expect(403, "key_not_held");
    h.scbor(&s, &path, b).await.ok();
}

/// spec 14.2 ("a device reaches a space only if the account is a member and the device
/// holds the account key that membership names") / server.md S-8, AUTHZ-1: a device of a
/// member that does not hold the membership key cannot extend the keyring (invite,
/// member, epoch, mounted genesis) nor create a space with a key it does not hold.
#[tokio::test]
async fn keyless_device_cannot_extend_keyring() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let (b, _bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Admin)]).await;
    // A second device of alice, enrolled with no grants (holds no account key).
    let d2 = Dev::new();
    let e = a.entry(
        common::enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&s, &mut a, e).await.ok();
    let s2 = h
        .session_for(&a.id, &d2, Some(h.srv.issue_id_token(&a.email)))
        .await;
    h.sget(&s2, &format!("/v1/spaces/{}/log", sp.hex()))
        .await
        .expect(403, "key_not_held");
    let exp = (h.now_ms() / 1000) as u64 + 3600;
    let mut t = sp.clone();
    let inv = resign(
        &t.invite([1; 16], "x@example.org", Role::Admin, exp, &a),
        &d2,
    );
    keyring(&h, &s2, vec![inv])
        .await
        .expect(403, "key_not_held");
    let mut t = sp.clone();
    let rm = resign(&t.remove_member(ids::MemberId(b.id), &a), &d2);
    let ep = resign(&t.epoch(&a, true), &d2);
    keyring(&h, &s2, vec![rm, ep])
        .await
        .expect(403, "key_not_held");
    let mut t = sp.clone();
    let ep = resign(&t.epoch(&a, true), &d2);
    keyring(&h, &s2, vec![ep]).await.expect(403, "key_not_held");
    // A mounted genesis under the space: the device must reach the parent as an admin.
    let (mut c, g) = sp.child_genesis(&a, &a);
    let g = resign(&g, &d2);
    c.id = ids::space_id_of_bytes(&g).0;
    c.entries = vec![g.clone()];
    c.hash = ids::keyring_entry_hash(&g).0;
    let e0 = resign(&c.epoch(&a, false), &d2);
    keyring(&h, &s2, vec![g, e0])
        .await
        .expect(403, "key_not_held");
    // A root space whose owner record names the primary key, created from d2.
    let (mut r, g) = Sp::genesis(&a, &[]);
    let g = resign(&g, &d2);
    r.id = ids::space_id_of_bytes(&g).0;
    r.entries = vec![g.clone()];
    r.hash = ids::keyring_entry_hash(&g).0;
    let e0 = resign(&r.epoch(&a, false), &d2);
    h.scbor(&s2, "/v1/spaces", space_create(&g, &e0))
        .await
        .expect(403, "key_not_held");
    // Nothing was committed: the primary-key device still extends the keyring.
    let inv = sp.invite([2; 16], "y@example.org", Role::Reader, exp, &a);
    keyring(&h, &s, vec![inv]).await.ok();
}

/// spec 7.9 / S-8 `authorize_space` step 3, AUTHZ-1: an expired machine member (here a
/// checkpointer) cannot append keyring entries.
#[tokio::test]
async fn expired_machine_cannot_extend_keyring() {
    let h = H::start().await;
    let (mut a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let m = h.create_machine(&mut a, &s).await;
    let mut rec: MemberRecord = record(&m, Role::Writer, false);
    rec.expires = Some((h.now_ms() / 1000) as u64 + 3600);
    rec.checkpointer = true;
    let add = sp.add_member(rec, &a, None);
    keyring(&h, &s, vec![add]).await.ok();
    let (mid, eh) = register_manifest(&h, &a, &sp).await;
    h.advance_secs(3700);
    let ms = h.session_for(&m.id, &m.dev, None).await;
    let ck = sp.peek_entry(
        KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: 0,
            head: ids::HEAD_0,
            edges_hash: ids::EdgesHash(eh),
            state_hash: ids::Hash32([7; 32]),
            manifest_id: ids::ManifestId(mid),
        }),
        &m,
    );
    keyring(&h, &ms, vec![ck]).await.expect(403, "not_member");
}

/// encoding.md E-6.4 (L2) parent key genuineness, enforced by the server (SEC-2): an admin
/// of a mounted space who is not a member of its parent cannot commit an epoch whose
/// `parent_wrap` names a key that is not one of the parent's mount keys, or an older one
/// than the space's previous `ParentWrap`; genuine keys commit.
#[tokio::test]
async fn parent_wrap_must_name_a_current_parent_mount_key() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (carol, cs) = person(&h, "carol@example.org").await;
    let mut p = create(&h, &a, &s, &[]).await;
    let (m, eh) = register_manifest(&h, &a, &p).await;
    let (mut c, g) = p.child_genesis(&a, &a);
    let e0 = c.epoch(&a, false);
    let ck = c.checkpoint(0, [0; 32], m, eh, &a);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![g, e0, ck], vec![], vec![(p.id, p.head)], None),
    )
    .await
    .ok();
    // Carol: a direct admin of the child only.
    let add = c.add_member(record(&carol, Role::Admin, false), &a, None);
    keyring(&h, &s, vec![add]).await.ok();
    h.sget(&cs, &format!("/v1/spaces/{}", p.hex()))
        .await
        .expect(403, "not_member");

    // A fresh key that is no mount key of the parent.
    let mut body = c.epoch_body(false);
    body.parent_wrap = Some(parent_wrap(&kem_public()));
    let bogus = c.peek_entry(KeyringBody::Epoch(body), &carol);
    keyring(&h, &cs, vec![bogus])
        .await
        .expect(400, "invalid_request");
    // The parent's genesis mount key commits.
    let ep = c.epoch(&carol, false);
    keyring(&h, &cs, vec![ep]).await.ok();
    // The parent rotates its mount key; the child moves to the new key.
    let old = p.mount_public.clone();
    let pe = p.epoch(&a, true);
    keyring(&h, &s, vec![pe]).await.ok();
    c.parent_mount = Some(p.mount_public.clone());
    let ep = c.epoch(&carol, false);
    keyring(&h, &cs, vec![ep]).await.ok();
    // Going back to the older parent key is refused.
    let mut body = c.epoch_body(false);
    body.parent_wrap = Some(parent_wrap(&old));
    let back = c.peek_entry(KeyringBody::Epoch(body), &carol);
    keyring(&h, &cs, vec![back])
        .await
        .expect(400, "invalid_request");
    let _ = CBytes::default();
}

/// SI-33 / S-9.3.1 genesis ("Accepted through POST /v1/spaces and, identically, inside a
/// KeyringAppend"), QUOTA-1: an over-quota owner cannot create a root space either way.
#[tokio::test]
async fn over_quota_space_creation_is_refused_on_both_routes() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    create(&h, &a, &s, &[]).await;
    h.srv.set_account_quota(a.id, 1).await;
    let (mut sp, g) = Sp::genesis(&a, &[]);
    let e0 = sp.epoch(&a, false);
    h.scbor(&s, "/v1/spaces", space_create(&g, &e0))
        .await
        .expect(403, "quota_exceeded");
    keyring(&h, &s, vec![g, e0])
        .await
        .expect(403, "quota_exceeded");
    h.sget(&s, &format!("/v1/spaces/{}", sp.hex()))
        .await
        .expect(404, "not_found");
}

/// A CBOR byte string of `n` bytes (a stand-in stored entry).
fn cbor_bstr(n: usize) -> Vec<u8> {
    let mut v = vec![0x5a];
    v.extend_from_slice(&(n as u32).to_be_bytes());
    v.resize(5 + n, 0xab);
    v
}

/// S-10.5.4 / S-10.3 chain read, DOS-1/INT-1: `GET .../keyring` and
/// `GET /v1/accounts/{id}/chain` stop before 16 MiB (at least one entry; the client
/// repeats with `after`).
#[tokio::test]
async fn keyring_and_chain_reads_are_byte_capped() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let sp = create(&h, &a, &s, &[]).await;
    let (space, acct) = (sp.id, a.id);
    write(&h, move |tx| {
        for n in 100..103u32 {
            tables::keyring::T.put(
                tx,
                &tables::keyring::key(&space, n),
                &tables::KeyringRow {
                    hash: [0; 32],
                    committed_ms: 0,
                    account_id: acct,
                    entry: cbor_bstr(6 << 20),
                },
            )?;
            tables::chain::T.put(tx, &tables::chain::key(&acct, n), &cbor_bstr(6 << 20))?;
        }
        tables::keyring::T.put(
            tx,
            &tables::keyring::key(&space, 200),
            &tables::KeyringRow {
                hash: [0; 32],
                committed_ms: 0,
                account_id: acct,
                entry: cbor_bstr(20 << 20),
            },
        )?;
        Ok(())
    })
    .await;
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/keyring?after=99", sp.hex()))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(split_seq(&r.body).len(), 2);
    let r = h
        .sget(&s, &format!("/v1/spaces/{}/keyring?after=199", sp.hex()))
        .await;
    assert_eq!(split_seq(&r.body).len(), 1, "at least one entry");
    let r = h
        .sget(&s, &format!("/v1/accounts/{}/chain?after=99", a.hex()))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(split_seq(&r.body).len(), 2);
}

/// DOS-4: the routes above 1 MiB are Session-only; an unauthenticated request is refused
/// with 401 before its body is read (the server answers while the body is still open).
#[tokio::test]
async fn unauthenticated_large_body_is_refused_before_reading() {
    let h = H::start().await;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = h.srv.url.trim_start_matches("http://").to_string();
    for (path, idem) in [
        ("/v1/keyring", ""),
        ("/v1/spaces", ""),
        ("/v1/keyring", "idempotency-key: k1\r\n"),
    ] {
        let mut c = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/cbor\r\n\
             content-length: 8000000\r\n{idem}\r\n"
        );
        c.write_all(head.as_bytes()).await.unwrap();
        c.write_all(&[0u8; 1024]).await.unwrap();
        // The body never completes: the answer must not wait for it.
        let mut buf = vec![0u8; 64];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), c.read(&mut buf))
            .await
            .expect("answered before the body completed")
            .unwrap();
        let line = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(line.starts_with("HTTP/1.1 401"), "{path}: {line}");
    }
}

/// spec 4.2 preselection / 14.2 ("which application it is (its OAuth client ID and
/// namespace)"), SPEC-3: an enrollment's `client_id` must be an audience of its ID token.
#[tokio::test]
async fn enrollment_client_id_must_match_the_id_token() {
    use fsync_proto::json::b64_encode;
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let d2 = Dev::new();
    let body = |client: &str| {
        json!({
            "id_token": h.srv.issue_id_token("a@x.org"),
            "device_id": hex::encode(d2.id),
            "dkem_public": b64_encode(d2.kem.public_key().as_bytes()),
            "dsig_public": b64_encode(d2.sig.public_key().as_bytes()),
            "client_id": client, "namespace": "org.x.app", "requested_key": "primary",
        })
    };
    h.post_json("/v1/enrollments", &body("org.other.app"))
        .await
        .expect(400, "invalid_request");
    h.post_json("/v1/enrollments", &body("fsync-test"))
        .await
        .ok();
    let _ = a;
}
