//! Log rules that touch other tables: links (S-7.4), version records and `versions:
//! none` (S-9.2 step 12, spec 8.5), manifest references (spec 10.4, 5.3), the over-quota
//! allowance (spec 11.4, S-9.5.4), truncation (spec 6.7, S-9.7), history-less adds into
//! mounted descendants (S-9.3.2), lease ids in a KeyringAppend (S-9.3 step 4), and
//! pagination of `GET /v1/spaces` (S-7.6).

mod common;
mod support;

use common::{Acct, H, Sess};
use fsync_proto::codec::Bytes as CBytes;
use fsync_proto::ids::{self, KeyId, MemberId};
use fsync_proto::keyring::{
    History, KeyringBody, LinkKeys, MemberAdd, MemberBody, MemberKind, MemberRecord, Role,
};
use fsync_server::store::tables;
use reqwest::Method;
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

async fn append(h: &H, s: &Sess, sp: &mut Sp, b: Vec<u8>) -> common::R {
    let r = h
        .scbor(s, &format!("/v1/spaces/{}/log", sp.hex()), b.clone())
        .await;
    if r.status == 200 {
        sp.committed(&b);
    }
    r
}

async fn keyring(h: &H, s: &Sess, entries: Vec<Vec<u8>>) -> common::R {
    h.scbor(
        s,
        "/v1/keyring",
        keyring_append(entries, vec![], vec![], None),
    )
    .await
}

async fn upgrade_tree(h: &H, session: &Sess, owner: &Acct, sp: &mut Sp) {
    let mut policy = fsync_proto::keyring::PolicyBody::default();
    policy
        .min_engine
        .insert(fsync_proto::op::TREE_ENGINE.into(), 2);
    let change = sp.entry(KeyringBody::Policy(policy), owner);
    keyring(h, session, vec![change]).await.ok();
}

#[tokio::test]
async fn new_checkpoint_features_require_a_signed_tree_upgrade_and_cannot_be_downgraded() {
    let h = H::start().await;
    let (a, s) = person(&h, "owner@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let path = format!("/v1/spaces/{}/trash/log", sp.hex());
    let batch = sp.batch(
        &a,
        vec![op(fsync_proto::op::OpPlain::Meta, [5; 32], sp.cur_epoch())],
    );
    h.scbor(&s, &path, batch)
        .await
        .expect(400, "invalid_request");
    upgrade_tree(&h, &s, &a, &mut sp).await;
    let change = sp.peek_entry(KeyringBody::Policy(Default::default()), &a);
    keyring(&h, &s, vec![change])
        .await
        .expect(400, "invalid_request");
}

/// A complete manifest of `owner` registered through `space` (S-4.4 rows).
async fn manifest(h: &H, owner: [u8; 32], space: [u8; 16]) -> ([u8; 32], [u8; 32]) {
    let m = common::rand32();
    let eh = ids::edges_hash(&[]).0;
    let now = h.now_ms();
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        tables::mstate::T.put(
            tx,
            &tables::mstate::key(&owner, &m),
            &tables::MStateRow {
                edges_hash: eh,
                received: 0,
                complete: true,
                live: false,
                space_id: space,
                created_ms: now,
            },
        )?;
        tables::mstate_pending::T.put(
            tx,
            &tables::mstate_pending::key(now, &owner, &m),
            &tables::Empty {},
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

async fn read<T: Send + 'static>(
    h: &H,
    f: impl FnMut(&mut dyn fsync_server::ReadTx) -> Result<T, fsync_server::ApiError> + Send + 'static,
) -> T {
    fsync_server::run_read(h.srv.server().state().meta.clone(), f)
        .await
        .unwrap()
}

async fn count_versions(h: &H, space: [u8; 16]) -> usize {
    read(h, move |tx| {
        let mut buf = Vec::new();
        let p = tables::version::prefix1(&space);
        Ok(tables::version::T
            .scan(
                tx,
                fsync_server::KeyRange::prefix(&p, &mut buf),
                100,
                fsync_server::Dir::Asc,
            )?
            .len())
    })
    .await
}

/// spec 7.6 / server.md S-7.4: a link member reads its one space (summary as reader,
/// keyring, log, checkpoints), cannot append, and cannot read another space.
#[tokio::test]
async fn link_reads_only_its_space() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let other = create(&h, &a, &s, &[]).await;
    let bearer = common::rand32();
    let kem = kem_public();
    let member = ids::link_id(&kem);
    let rec = MemberRecord {
        kind: MemberKind::Link,
        link: Some(LinkKeys {
            kem_public: kem,
            sig_public: None,
            bearer_hash: ids::Hash32(fsync_crypto::link::bearer_hash(&bearer)),
        }),
        role: Role::Reader,
        key_id: KeyId(member.0),
        member,
        expires: None,
        key_gen: 0,
        chain_len: 0,
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: false,
    };
    let add = sp.add_member(rec.clone(), &a, None);
    keyring(&h, &s, vec![add]).await.ok();
    // The same bearer in another space is refused (one space per bearer, SI-58).
    let mut o2 = other.clone();
    let dup = o2.add_member(rec, &a, None);
    keyring(&h, &s, vec![dup])
        .await
        .expect(400, "invalid_request");
    let b1 = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
    append(&h, &s, &mut sp, b1).await.ok();

    let auth = format!("FSync-Link {}", fsync_proto::json::b64_encode(&bearer));
    let get = |path: String| {
        h.send(
            h.http
                .get(h.url(&path))
                .header("authorization", auth.clone()),
        )
    };
    let v = get(format!("/v1/spaces/{}", sp.hex())).await.ok();
    assert_eq!(v["role"], "reader");
    assert_eq!(v["checkpointer"], false);
    let r = get(format!("/v1/spaces/{}/keyring", sp.hex())).await;
    assert_eq!(split_seq(&r.body).len(), sp.entries.len());
    let r = get(format!("/v1/spaces/{}/log", sp.hex())).await;
    assert_eq!(split_seq(&r.body).len(), 1);
    get(format!("/v1/spaces/{}/checkpoints", sp.hex()))
        .await
        .ok();
    get(format!("/v1/spaces/{}", other.hex()))
        .await
        .expect(404, "not_found");
    let r = h
        .send(
            h.http
                .post(h.url(&format!("/v1/spaces/{}/log", sp.hex())))
                .header("authorization", auth.clone())
                .header("content-type", "application/cbor")
                .body(Vec::<u8>::new()),
        )
        .await;
    r.expect(401, "unauthorized");
    // Removing the link revokes the bearer.
    let rm = sp.remove_member(member, &a);
    let ep = sp.epoch(&a, true);
    keyring(&h, &s, vec![rm, ep]).await.ok();
    get(format!("/v1/spaces/{}", sp.hex()))
        .await
        .expect(401, "unauthorized");
}

/// spec 10.4 step 3, 5.3 / server.md S-9.2 step 12: a version op needs a complete
/// manifest (`missing_chunk`) with the registered `edges_hash` (`invalid_request`); it
/// makes the manifest live, references it, and supersedes its parents.
#[tokio::test]
async fn version_records_and_manifest_refs() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();
    let unknown = sp.batch(&a, vec![version_op(5, [0xab; 32], [0; 32], vec![], e)]);
    append(&h, &s, &mut sp, unknown)
        .await
        .expect(422, "missing_chunk");
    let (m1, eh1) = manifest(&h, a.id, sp.id).await;
    let wrong = sp.batch_with(
        &a,
        1,
        sp.len(),
        (sp.seq, sp.head),
        vec![version_op(5, m1, [1; 32], vec![], e)],
    );
    append(&h, &s, &mut sp, wrong)
        .await
        .expect(400, "invalid_request");
    let v1 = version_op(5, m1, eh1, vec![], e);
    let vid1 = version_id_of(&v1);
    let b = sp.batch_with(&a, 1, sp.len(), (sp.seq, sp.head), vec![v1]);
    sp.devseq.insert(a.dev.id, 1);
    append(&h, &s, &mut sp, b).await.ok();
    let (m2, eh2) = manifest(&h, a.id, sp.id).await;
    let v2 = version_op(5, m2, eh2, vec![vid1], e);
    let b = sp.batch(&a, vec![v2]);
    append(&h, &s, &mut sp, b).await.ok();

    let (owner, space) = (a.id, sp.id);
    let (rows, live, refs) = read(&h, move |tx| {
        let mut buf = Vec::new();
        let p = tables::version::prefix1(&space);
        let rows = tables::version::T.scan(
            tx,
            fsync_server::KeyRange::prefix(&p, &mut buf),
            100,
            fsync_server::Dir::Asc,
        )?;
        let live = tables::mstate::T
            .get(tx, &tables::mstate::key(&owner, &m1))?
            .unwrap()
            .live;
        let refs = tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, &m2))?;
        Ok((
            rows.into_iter().map(|(_, r)| r).collect::<Vec<_>>(),
            live,
            refs,
        ))
    })
    .await;
    assert_eq!(rows.len(), 2);
    assert!(rows[0].superseded, "v1 superseded by v2");
    assert!(!rows[1].superseded);
    assert_eq!(rows[1].parents, vec![vid1]);
    assert!(live);
    assert_eq!(refs, 1);
}

#[tokio::test]
async fn discard_requires_the_owner_and_current_head_and_releases_only_target_versions() {
    use fsync_proto::op::OpPlain;
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, other) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Admin)]).await;
    upgrade_tree(&h, &s, &a, &mut sp).await;
    let space = sp.id;
    let path = format!("/v1/spaces/{}/trash/log", sp.hex());
    let e = sp.cur_epoch();
    let (m, hash) = manifest(&h, a.id, space).await;
    let (m2, hash2) = manifest(&h, a.id, space).await;
    let one = version_op(5, m, hash, vec![], e);
    let two = version_op(5, m2, hash2, vec![], e);
    let heads = vec![version_id_of(&one), version_id_of(&two)];
    let initial = sp.batch(&a, vec![one, two, version_op(6, m, hash, vec![], e)]);
    append(&h, &s, &mut sp, initial).await.ok();
    let marker = || op(OpPlain::Meta, [5; 32], e);
    let ops = || vec![tombstone_op(5, heads.clone(), e), marker()];
    let admin = sp.batch_with(&b, 1, sp.len(), (sp.seq, sp.head), ops());
    h.scbor(&other, &path, admin).await.expect(403, "not_admin");
    let stale = sp.batch_with(&a, 2, sp.len(), (sp.seq, sp.head), ops());
    let change = sp.batch(&b, vec![tree_op(6, e)]);
    append(&h, &other, &mut sp, change).await.ok();
    h.scbor(&s, &path, stale).await.expect(409, "head_conflict");
    let attempt = |ops| sp.batch_with(&a, 2, sp.len(), (sp.seq, sp.head), ops);
    for omitted in [vec![marker()], vec![marker(), tree_op(5, e)]] {
        h.scbor(&s, &path, attempt(omitted))
            .await
            .expect(409, "head_conflict");
    }
    let mut big = marker();
    big.ct = CBytes(vec![0x42; 512]);
    h.scbor(
        &s,
        &path,
        attempt(vec![big, tombstone_op(5, heads.clone(), e)]),
    )
    .await
    .expect(400, "invalid_request");
    h.scbor(&s, &path, attempt(vec![tombstone_op(5, heads.clone(), e)]))
        .await
        .expect(400, "invalid_request");
    h.scbor(
        &s,
        &path,
        attempt(vec![marker(), version_op(5, m, hash, heads.clone(), e)]),
    )
    .await
    .expect(400, "invalid_request");
    h.scbor(
        &s,
        &path,
        attempt(vec![marker(), tombstone_op(5, vec![heads[0]], e)]),
    )
    .await
    .expect(409, "head_conflict");
    assert_eq!(count_versions(&h, space).await, 3);
    // An ordinary small write is blocked even before this discard.
    h.srv.set_account_quota(a.id, 1).await;
    let day = (h.now_ms() / 86_400_000) as u32;
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        tables::overquota_day::T.add(tx, &tables::overquota_day::key(&space, day), 1 << 20)?;
        Ok::<_, fsync_server::ApiError>(())
    })
    .await
    .unwrap();
    h.scbor(
        &s,
        &format!("/v1/spaces/{}/log", sp.hex()),
        attempt(vec![marker()]),
    )
    .await
    .expect(403, "quota_exceeded");
    let confirmed = attempt(ops());
    let response = h.scbor(&s, &path, confirmed.clone()).await.ok();
    assert_eq!(response, h.scbor(&s, &path, confirmed).await.ok());
    assert_eq!(count_versions(&h, space).await, 1);
    let refs = read(&h, move |tx| {
        Ok((
            tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, &m))?,
            tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, &m2))?,
        ))
    })
    .await;
    assert_eq!(
        refs,
        (1, 0),
        "an unrelated copy still references the first manifest"
    );
}

#[tokio::test]
async fn derived_objects_follow_the_source_version_across_replacement_replay_and_discard() {
    use fsync_proto::op::{OpPlain, SnapshotPlain};
    let h = H::start().await;
    let (a, s) = person(&h, "writer@example.org").await;
    let (b, t) = person(&h, "editor@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    upgrade_tree(&h, &s, &a, &mut sp).await;
    let e = sp.cur_epoch();
    let space = sp.id;
    let (src, hash) = manifest(&h, a.id, space).await;
    let (cover, _) = manifest(&h, a.id, space).await;
    let (pdf, _) = manifest(&h, a.id, space).await;
    let (new, _) = manifest(&h, a.id, space).await;
    let first = version_op(5, src, hash, vec![], e);
    let v = version_id_of(&first);
    let batch = sp.batch(&a, vec![first, version_op(6, cover, hash, vec![], e)]);
    append(&h, &s, &mut sp, batch).await.ok();
    let prefix = format!(
        "/v1/spaces/{}/derived/{}/{}",
        sp.hex(),
        hex::encode([5; 32]),
        hex::encode(v)
    );
    let path = |slot| format!("{prefix}/{slot}/log");
    let ops = |m| {
        vec![
            op(OpPlain::Meta, [7; 32], e),
            op(
                OpPlain::Snapshot(SnapshotPlain {
                    manifest_id: ids::ManifestId(m),
                    edges_hash: ids::EdgesHash(hash),
                }),
                [0; 32],
                e,
            ),
        ]
    };
    let counts = || {
        read(&h, move |tx| {
            let mut totals = [0; 4];
            for (i, m) in [src, cover, pdf, new].iter().enumerate() {
                totals[i] =
                    tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, m))?;
            }
            Ok(totals)
        })
    };
    let by_editor = sp.batch(&b, ops(pdf));
    h.scbor(&t, &path(1), by_editor)
        .await
        .expect(403, "not_writer");
    let bad = sp.batch_with(&a, 2, sp.len(), (sp.seq, sp.head), vec![tree_op(5, e)]);
    h.scbor(&s, &path(0), bad)
        .await
        .expect(400, "invalid_request");
    assert_eq!(counts().await, [1, 1, 0, 0]);
    let original = sp.batch(&a, ops(cover));
    h.scbor(&s, &path(0), original.clone()).await.ok();
    sp.committed(&original);
    for (slot, m) in [(1, pdf), (0, new)] {
        let b = sp.batch(&a, ops(m));
        h.scbor(&s, &path(slot), b.clone()).await.ok();
        sp.committed(&b);
    }
    h.scbor(&s, &path(0), original).await.ok();
    assert_eq!(counts().await, [1, 1, 1, 1]);
    let remove = sp.batch(
        &a,
        vec![tombstone_op(5, vec![v], e), op(OpPlain::Meta, [5; 32], e)],
    );
    h.scbor(
        &s,
        &format!("/v1/spaces/{}/trash/log", sp.hex()),
        remove.clone(),
    )
    .await
    .ok();
    sp.committed(&remove);
    assert_eq!(counts().await, [0, 1, 0, 0]);
    let late = sp.batch(&a, ops(cover));
    h.scbor(&s, &path(0), late)
        .await
        .expect(409, "head_conflict");
    assert_eq!(counts().await, [0, 1, 0, 0]);
}

/// PROTOCOL.md 8.7: truncation removes the log row of a version that is still current. Its
/// author can attach previews afterwards, and nobody else can.
#[tokio::test]
async fn previews_can_be_attached_after_the_source_log_row_is_truncated() {
    use fsync_proto::op::{OpPlain, SnapshotPlain};
    let h = H::start().await;
    let (a, s) = person(&h, "writer@example.org").await;
    let (b, _) = person(&h, "editor@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    upgrade_tree(&h, &s, &a, &mut sp).await;
    let e = sp.cur_epoch();
    let space = sp.id;
    let (src, hash) = manifest(&h, a.id, space).await;
    let ops = [5, 6].map(|node| version_op(node, src, hash, vec![], e));
    let ids = ops.each_ref().map(version_id_of);
    let batch = sp.batch(&a, ops.to_vec());
    append(&h, &s, &mut sp, batch).await.ok();
    // Node 6 was written by an older server.
    let author = a.id;
    fsync_server::run_write(h.srv.server().state().meta.clone(), move |tx| {
        let key = tables::version::key(&space, &[6; 32], 1, 1);
        let mut row = tables::version::T.get(tx, &key)?.unwrap();
        assert_eq!(row.author.take(), Some(author));
        tables::version::T.put(tx, &key, &row)
    })
    .await
    .unwrap();
    let path = |i: usize| {
        format!(
            "/v1/spaces/{}/derived/{}/{}/0/log",
            hex::encode(space),
            hex::encode([5 + i as u8; 32]),
            hex::encode(ids[i])
        )
    };
    let attach = |m| {
        vec![
            op(OpPlain::Meta, [7; 32], e),
            op(
                OpPlain::Snapshot(SnapshotPlain {
                    manifest_id: ids::ManifestId(m),
                    edges_hash: ids::EdgesHash(hash),
                }),
                [0; 32],
                e,
            ),
        ]
    };
    for node in [0, 1] {
        let (cover, _) = manifest(&h, a.id, space).await;
        let batch = sp.batch(&a, attach(cover));
        h.scbor(&s, &path(node), batch.clone()).await.ok();
        sp.committed(&batch);
    }
    for node in [11, 12] {
        let batch = sp.batch(&a, vec![tree_op(node, e)]);
        append(&h, &s, &mut sp, batch).await.ok();
    }
    h.sget(&s, &format!("/v1/spaces/{}/log?after=4", sp.hex()))
        .await
        .ok();
    let (m, eh) = manifest(&h, a.id, space).await;
    let head = sp.head;
    let checkpoint = sp.checkpoint(sp.seq, head, m, eh, &a);
    keyring(&h, &s, vec![checkpoint]).await.ok();
    h.advance_secs(8 * 86_400);
    h.srv.run_maintenance_once().await;
    let gone = read(&h, move |tx| {
        Ok(!tables::log::T.exists(tx, &tables::log::key(&space, 1))?)
    })
    .await;
    assert!(gone, "the source log row was not truncated");

    let (s, t) = (h.session(&a).await, h.session(&b).await);
    let (cover, _) = manifest(&h, a.id, space).await;
    let by_editor = sp.batch(&b, attach(cover));
    h.scbor(&t, &path(0), by_editor)
        .await
        .expect(403, "not_writer");
    let batch = sp.batch(&a, attach(cover));
    h.scbor(&s, &path(0), batch.clone()).await.ok();
    sp.committed(&batch);
    // Without a recorded author no refresh can help, so this is not a conflict.
    let (other, _) = manifest(&h, a.id, space).await;
    let batch = sp.batch(&a, attach(other));
    h.scbor(&s, &path(1), batch).await.expect(410, "gone");
    let refs = read(&h, move |tx| {
        let count = |tx: &mut dyn fsync_server::ReadTx, m| {
            tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, m))
        };
        Ok((count(tx, &cover)?, count(tx, &other)?))
    })
    .await;
    assert_eq!(refs, (1, 0));
}

/// spec 8.5 "versions: none" / server.md S-9.2 step 12: a superseded record is removed as
/// soon as its successor commits; a tombstoned node loses every record.
#[tokio::test]
async fn versions_none_prunes_at_commit() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    h.srv
        .set_namespace_policy(
            NS,
            &format!(
                r#"{{"namespace":"{NS}","name":"Drive","retention":{{"versions":"none","trash_days":0}}}}"#
            ),
        )
        .await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();
    let (m1, eh1) = manifest(&h, a.id, sp.id).await;
    let (m2, eh2) = manifest(&h, a.id, sp.id).await;
    let v1 = version_op(5, m1, eh1, vec![], e);
    let vid1 = version_id_of(&v1);
    let b = sp.batch(&a, vec![v1]);
    append(&h, &s, &mut sp, b).await.ok();
    let v2 = version_op(5, m2, eh2, vec![vid1], e);
    let vid2 = version_id_of(&v2);
    let b = sp.batch(&a, vec![v2]);
    append(&h, &s, &mut sp, b).await.ok();
    let space = sp.id;
    assert_eq!(
        count_versions(&h, space).await,
        1,
        "the superseded record is gone"
    );
    let refs = read(&h, move |tx| {
        Ok(tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, &m1))?)
    })
    .await;
    assert_eq!(refs, 0, "its manifest reference was released");
    let t = tombstone_op(5, vec![vid2], e);
    let b = sp.batch(&a, vec![t]);
    append(&h, &s, &mut sp, b).await.ok();
    assert_eq!(
        count_versions(&h, space).await,
        0,
        "a deleted node has no records left"
    );
}

/// spec 11.4 / server.md S-9.5.4, SI-62: over quota, a client delete (tombstone + its
/// 256-byte tree delete) is free; small ops are accepted within the 1 MiB daily
/// allowance; large ops are `quota_exceeded`.
#[tokio::test]
async fn over_quota_allowance() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    h.srv.set_account_quota(a.id, 1).await;
    let e = sp.cur_epoch();
    let free = sp.batch(&a, vec![tombstone_op(3, vec![[1; 32]], e), tree_op(3, e)]);
    append(&h, &s, &mut sp, free).await.ok();
    let small = sp.batch(&a, vec![tree_op(4, e)]);
    append(&h, &s, &mut sp, small).await.ok();
    let big = sp.batch_with(
        &a,
        3,
        sp.len(),
        (sp.seq, sp.head),
        vec![big_tree_op(5, e, 8192)],
    );
    append(&h, &s, &mut sp, big)
        .await
        .expect(403, "quota_exceeded");
    // Keyring entries are never blocked by quota (SI-33).
    let exp = (h.now_ms() / 1000) as u64 + 3600;
    let inv = sp.invite([3; 16], "q@example.org", Role::Reader, exp, &a);
    keyring(&h, &s, vec![inv]).await.ok();
}

/// spec 6.7 / server.md S-9.7.1, S-10.5.6, S-11.4: once the truncation pass removed batches
/// behind a checkpoint past its window, reads before `oldest_seq` are `seq_truncated`.
#[tokio::test]
async fn truncated_log_reads() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let e = sp.cur_epoch();
    for i in 0..3u8 {
        let b = sp.batch(&a, vec![tree_op(i + 1, e)]);
        append(&h, &s, &mut sp, b).await.ok();
    }
    // Present position 3 for the device.
    h.sget(&s, &format!("/v1/spaces/{}/log?after=3", sp.hex()))
        .await
        .ok();
    let (m, eh) = manifest(&h, a.id, sp.id).await;
    let head = sp.head;
    let ck = sp.checkpoint(3, head, m, eh, &a);
    keyring(&h, &s, vec![ck]).await.ok();
    h.advance_secs(8 * 86_400);
    h.srv.run_maintenance_once().await;
    let s = h.session(&a).await;
    let v = h.sget(&s, &format!("/v1/spaces/{}", sp.hex())).await.ok();
    assert_eq!(v["oldest_seq"], 4);
    let r = h.sget(&s, &format!("/v1/spaces/{}/log", sp.hex())).await;
    r.expect(410, "seq_truncated");
    assert_eq!(r.json()["oldest_seq"], 4);
    h.sget(&s, &format!("/v1/spaces/{}/log?after=3", sp.hex()))
        .await
        .ok();
    // The truncated batches no longer appear, but a batch seen at a truncated position
    // is still checked against the head index (S-9.2 step 10, SI-49).
    let ok = sp.batch_with(&a, 4, sp.len(), (2, [0; 32]), vec![tree_op(9, e)]);
    append(&h, &s, &mut sp, ok)
        .await
        .expect(400, "invalid_request");
}

/// spec 4.4, 7.4 step 5 / server.md S-9.3.2: a history-less add in a parent requires each
/// inherited copy in a mounted descendant to be immediately followed by a history-break
/// epoch of that descendant.
#[tokio::test]
async fn historyless_add_into_descendant() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, _bs) = person(&h, "bob@example.org").await;
    let p = create(&h, &a, &s, &[]).await;
    let (m, eh) = manifest(&h, a.id, p.id).await;
    let (mut c, g) = p.child_genesis(&a, &a);
    let e0 = c.epoch(&a, false);
    let ck = c.checkpoint(0, [0; 32], m, eh, &a);
    keyring(&h, &s, vec![g, e0, ck]).await.ok();

    // Parent: history-less add + break epoch.
    let mut p2 = p.clone();
    let mut rec = record(&b, Role::Writer, false);
    rec.first_epoch = p2.cur_epoch() + 1;
    p2.members.insert(rec.member, rec.clone());
    let add = p2.entry(
        KeyringBody::Member(MemberBody::Add(MemberAdd {
            wraps: vec![],
            record: rec.clone(),
            invite_id: None,
        })),
        &a,
    );
    let mut pb = p2.epoch_body(true);
    pb.history = Some(History::Bridge {
        r#box: sym(0x22),
        wraps: p2
            .members
            .values()
            .filter(|m| !m.inherited && m.first_epoch < pb.epoch)
            .map(wrap_of)
            .collect(),
        parent_wrap: None,
    });
    p2.epoch = Some(pb.epoch);
    let pep = p2.entry(KeyringBody::Epoch(pb), &a);
    // Child: inherited add, without its break epoch → invalid.
    let mut c2 = c.clone();
    let iadd = c2.add_member(record(&b, Role::Writer, true), &a, None);
    keyring(&h, &s, vec![add.clone(), pep.clone(), iadd.clone()])
        .await
        .expect(400, "invalid_request");
    // With the child's break epoch → commits.
    let mut cb = c2.epoch_body(true);
    cb.history = Some(History::Bridge {
        r#box: sym(0x23),
        wraps: vec![],
        parent_wrap: c2.parent_mount.as_ref().map(parent_wrap),
    });
    c2.epoch = Some(cb.epoch);
    let cep = c2.entry(KeyringBody::Epoch(cb), &a);
    keyring(&h, &s, vec![add, pep, iadd, cep]).await.ok();
    let _ = (&mut c, CBytes::default(), MemberId([0; 32]));
}

/// server.md S-9.3 step 4: a `lease_id` that is not the caller's live lease is
/// `invalid_request`; the right one passes.
#[tokio::test]
async fn keyring_append_lease_id() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let sp = create(&h, &a, &s, &[]).await;
    let v = h
        .sreq(
            &s,
            Method::POST,
            &format!("/v1/spaces/{}/lease", sp.hex()),
            Vec::new(),
            None,
        )
        .await
        .ok();
    let lease = v["lease_id"].as_str().unwrap().to_string();
    let exp = (h.now_ms() / 1000) as u64 + 3600;
    let inv = sp.peek_entry(
        KeyringBody::Invite(fsync_proto::keyring::InviteBody::Create(
            fsync_proto::keyring::InviteCreate {
                role: Role::Reader,
                email: "q@example.org".into(),
                secret: None,
                expires: exp,
                invite_id: fsync_proto::ids::InviteId([8; 16]),
                with_history: true,
            },
        )),
        &a,
    );
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![inv.clone()], vec![], vec![], Some("l_wrong")),
    )
    .await
    .expect(400, "invalid_request");
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![inv], vec![], vec![(sp.id, sp.head)], Some(&lease)),
    )
    .await
    .ok();
}

/// server.md S-7.6, S-10.5.2: `GET /v1/spaces` pages by space id with `next`.
#[tokio::test]
async fn list_spaces_paginates() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut ids_ = Vec::new();
    for _ in 0..3 {
        ids_.push(create(&h, &a, &s, &[]).await.hex());
    }
    ids_.sort();
    let p1 = h.sget(&s, "/v1/spaces?limit=2").await.ok();
    let items: Vec<String> = p1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["space_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(items, ids_[..2]);
    let next = p1["next"].as_str().unwrap();
    assert_eq!(next, ids_[1]);
    let p2 = h
        .sget(&s, &format!("/v1/spaces?limit=2&after={next}"))
        .await
        .ok();
    assert_eq!(p2["items"][0]["space_id"], ids_[2]);
    assert!(p2.get("next").is_none());
    h.sget(&s, "/v1/spaces?after=zz")
        .await
        .expect(400, "invalid_request");
}

/// spec 7.3 `account-key` / server.md S-9.3.1 K10: signed by the member it concerns; the
/// public key must be the chain's key of that generation, and `chain_len` within the
/// chain; afterwards the membership names the new key (`key_not_held` for devices
/// without it).
#[tokio::test]
async fn account_key_entries() {
    use fsync_proto::chain::{ChainBody, Signer};
    use fsync_proto::keyring::AccountKeyBody;
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (mut b, bs) = person(&h, "bob@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let body = common::add_key_body(&b.dev.id);
    let ChainBody::AddKey(k) = &body else {
        unreachable!()
    };
    let (key_id, public) = (k.key_id, k.public.clone());
    let e = b.entry(
        body.clone(),
        Signer::Device(fsync_proto::ids::DeviceId(b.dev.id)),
        &b.dev.sig,
    );
    h.append(&bs, &mut b, e).await.ok();
    let mk = |public: CBytes, chain_len: u32| {
        KeyringBody::AccountKey(AccountKeyBody {
            key_id,
            public,
            key_gen: 0,
            chain_len,
        })
    };
    // An account-key entry always concerns its signer: a non-member does not reach the
    // space (spec 14.2, S-8 `authorize_space`) → not_member.
    let (x, xs) = person(&h, "stranger@example.org").await;
    let by_stranger = sp.peek_entry(mk(public.clone(), b.len), &x);
    keyring(&h, &xs, vec![by_stranger])
        .await
        .expect(403, "not_member");
    // A public key that is not the chain's.
    let wrong = sp.peek_entry(mk(kem_public(), b.len), &b);
    keyring(&h, &bs, vec![wrong])
        .await
        .expect(400, "invalid_request");
    // chain_len beyond the chain.
    let long = sp.peek_entry(mk(public.clone(), b.len + 5), &b);
    keyring(&h, &bs, vec![long])
        .await
        .expect(400, "invalid_request");
    // chain_len before the key existed.
    let early = sp.peek_entry(mk(public.clone(), 1), &b);
    keyring(&h, &bs, vec![early])
        .await
        .expect(400, "invalid_request");
    let ok = sp.entry(mk(public, b.len), &b);
    keyring(&h, &bs, vec![ok]).await.ok();
    h.sget(&bs, &format!("/v1/spaces/{}", sp.hex())).await.ok();
    let row = {
        let (space, acct) = (sp.id, b.id);
        read(&h, move |tx| {
            Ok(tables::member::T
                .get(tx, &tables::member::key(&space, &acct))?
                .unwrap())
        })
        .await
    };
    assert_eq!(row.key_id, Some(key_id.0));
    let _ = MemberId(b.id);
}

async fn keyring_len(h: &H, s: &Sess, p: &Sp) -> usize {
    let r = h.sget(s, &format!("/v1/spaces/{}/keyring", p.hex())).await;
    split_seq(&r.body).len()
}

async fn log_len(h: &H, s: &Sess, p: &Sp) -> usize {
    let r = h.sget(s, &format!("/v1/spaces/{}/log", p.hex())).await;
    split_seq(&r.body).len()
}

async fn space_manifest_refs(h: &H, space: [u8; 16], m: [u8; 32]) -> i64 {
    read(h, move |tx| {
        Ok(tables::space_manifest::T.get(tx, &tables::space_manifest::key(&space, &m))?)
    })
    .await
}

/// spec 7.5 / server.md S-9.3 step 9, S-9.3.3, S-9.2 step 12: a full promotion
/// `[genesis', epoch0', checkpoint']` with an S' version batch (at `keyring_len = 3`) that
/// reuses the parent's manifest and the parent's `moved` batch listed first, under
/// `versions: none`. Pruning is deferred to the end of the request, so the S' reference
/// still resolves through the parent.
#[tokio::test]
async fn promotion_with_batches_under_versions_none() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    h.srv
        .set_namespace_policy(
            NS,
            &format!(
                r#"{{"namespace":"{NS}","name":"Drive","retention":{{"versions":"none","trash_days":0}}}}"#
            ),
        )
        .await;
    let mut p = create(&h, &a, &s, &[]).await;
    let e = p.cur_epoch();
    let (m1, eh1) = manifest(&h, a.id, p.id).await;
    let v1 = version_op(5, m1, eh1, vec![], e);
    let vid1 = version_id_of(&v1);
    let b = p.batch(&a, vec![v1]);
    append(&h, &s, &mut p, b).await.ok();
    assert_eq!(space_manifest_refs(&h, p.id, m1).await, 1);

    let (mck, ehck) = manifest(&h, a.id, p.id).await;
    let (mut c, g) = p.child_genesis(&a, &a);
    let e0 = c.epoch(&a, false);
    let ck = c.checkpoint(0, [0; 32], mck, ehck, &a);
    let pb = p.batch(&a, vec![moved_op(5, vec![vid1], e)]);
    let cb = c.batch(&a, vec![version_op(6, m1, eh1, vec![], c.cur_epoch())]);
    assert_eq!(c.len(), 3);
    let v = h
        .scbor(
            &s,
            "/v1/keyring",
            keyring_append(
                vec![g, e0, ck],
                vec![pb.clone(), cb.clone()],
                vec![(p.id, p.head)],
                None,
            ),
        )
        .await
        .ok();
    assert_eq!(v["batches"][0]["space_id"], p.hex());
    assert_eq!(v["batches"][0]["seq"], 2);
    assert_eq!(v["batches"][1]["space_id"], c.hex());
    assert_eq!(v["batches"][1]["seq"], 1);
    p.committed(&pb);
    c.committed(&cb);
    // P keeps only its `moved` head; S' holds the version and the manifest reference.
    assert_eq!(count_versions(&h, p.id).await, 1);
    assert_eq!(count_versions(&h, c.id).await, 1);
    assert_eq!(space_manifest_refs(&h, p.id, m1).await, 0);
    assert_eq!(space_manifest_refs(&h, c.id, m1).await, 1);
    let r = h.sget(&s, &format!("/v1/spaces/{}/log", c.hex())).await;
    assert_eq!(split_seq(&r.body).len(), 1);
}

/// spec 6.4 step 2, 7.3 / server.md S-9.3 step 9: a batch inside a KeyringAppend is signed
/// against the keyring after the request's own entries (else `stale_keyring`), and any
/// failing batch rolls back the whole request (entries and earlier batches).
#[tokio::test]
async fn keyring_append_batches_are_atomic() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut p = create(&h, &a, &s, &[]).await;
    let e = p.cur_epoch();
    let exp = (h.now_ms() / 1000) as u64 + 3600;
    // Signed at the pre-request length → stale_keyring with the post-entries length.
    let mut p2 = p.clone();
    let inv = p2.invite([1; 16], "x@example.org", Role::Reader, exp, &a);
    let stale = p.batch_with(&a, 1, p.len(), (0, p.head), vec![tree_op(1, e)]);
    let r = h
        .scbor(
            &s,
            "/v1/keyring",
            keyring_append(vec![inv.clone()], vec![stale], vec![], None),
        )
        .await;
    r.expect(409, "stale_keyring");
    assert_eq!(r.json()["keyring_n"], p2.len());
    assert_eq!(keyring_len(&h, &s, &p).await, p.entries.len());
    assert_eq!(log_len(&h, &s, &p).await, 0);
    // Signed after the entries → commits together.
    let good = p2.batch_with(&a, 1, p2.len(), (0, p2.head), vec![tree_op(1, e)]);
    h.scbor(
        &s,
        "/v1/keyring",
        keyring_append(vec![inv], vec![good.clone()], vec![], None),
    )
    .await
    .ok();
    p = p2;
    p.devseq.insert(a.dev.id, 1);
    p.committed(&good);

    // A second batch failing (device_seq gap) rolls back the entry and the first batch.
    let mut p3 = p.clone();
    let inv2 = p3.invite([2; 16], "y@example.org", Role::Reader, exp, &a);
    let b1 = p3.batch_with(&a, 2, p3.len(), (p.seq, p.head), vec![tree_op(2, e)]);
    let b2 = p3.batch_with(&a, 4, p3.len(), (p.seq, p.head), vec![tree_op(3, e)]);
    let r = h
        .scbor(
            &s,
            "/v1/keyring",
            keyring_append(vec![inv2], vec![b1.clone(), b2], vec![], None),
        )
        .await;
    r.expect(409, "bad_device_seq");
    assert_eq!(r.json()["seq"], 2);
    assert_eq!(keyring_len(&h, &s, &p).await, p.entries.len());
    assert_eq!(log_len(&h, &s, &p).await, 1);
    // The first batch alone still commits at seq 2 (it was never stored).
    let b1 = p.batch_with(&a, 2, p.len(), (p.seq, p.head), vec![tree_op(2, e)]);
    assert_eq!(append(&h, &s, &mut p, b1).await.ok()["seq"], 2);
}
