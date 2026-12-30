//! Clock-dependent storage rules, exercised by advancing the shared `OffsetClock` and
//! running the workers (server.md S-16 "Every Clock-dependent rule MUST have a test that
//! advances clock and calls workers.run_all_once()"; S-12; spec 6.7, 8.5, 10, 11).

mod common;
mod storage_util;

use common::{Acct, H};
use fsync_proto::codec::{Bytes as CBytes, Decode, Encode};
use fsync_proto::ids::{
    AccountId, DeviceId, EdgesHash, Hash32, Head, ManifestId, NodeTag, SpaceId, VersionId,
};
use fsync_proto::log::Batch;
use fsync_proto::op::{OpEnvelope, OpPlain, TombstonePlain, VersionPlain};
use fsync_server::BlobKey;
use fsync_server::domain::manifests::unref_manifest;
use fsync_server::domain::quota::{BatchQuota, batch_quota, record_batch_quota};
use fsync_server::domain::retention::prune_node_versions_none;
use fsync_server::domain::truncation;
use fsync_server::store::tables::{self, CheckpointRow, Empty, LogRow, VersionIdRow, VersionRow};
use fsync_server::testing::TestOptions;
use fsync_server::workers::storage::truncate_space;
use serde_json::json;
use storage_util::*;

const DAY_S: u64 = 86_400;

async fn setup(h: &H) -> (Acct, common::Sess, [u8; 16]) {
    let a = h.create_person("owner@example.com").await;
    let s = h.session(&a).await;
    let space = seed_space(h, &a, NS).await;
    (a, s, space)
}

async fn owner_row(h: &H, o: [u8; 32], c: [u8; 32]) -> Option<tables::OwnerChunkRow> {
    r(h, move |tx| {
        Ok(tables::owner_chunk::T.get(tx, &tables::owner_chunk::key(&o, &c))?)
    })
    .await
}

async fn blob_file(h: &H, c: [u8; 32]) -> Option<u64> {
    h.srv.server().state().blobs.len(BlobKey(c)).await.unwrap()
}

async fn mstate_exists(h: &H, o: [u8; 32], m: [u8; 32]) -> bool {
    r(h, move |tx| {
        Ok(tables::mstate::T.exists(tx, &tables::mstate::key(&o, &m))?)
    })
    .await
}

// ---------------------------------------------------------------------------------------
// Reservations
// ---------------------------------------------------------------------------------------

/// spec 11.2 step 2 (S-12.1 Reservations): unused reserved bytes are released after 24
/// hours.
#[tokio::test]
async fn reservation_expires_after_24h_spec_11_2() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let rid = reserve(&h, &s, &space, 1_000).await;
    let (c, _) = chunk(1, 300);
    upload(&h, &s, &space, &[&c]).await;
    let reserved = || {
        counter(
            &h,
            tables::acct_reserved::T,
            tables::acct_reserved::key(&a.id),
        )
    };
    assert_eq!(reserved().await, 1_000);
    h.advance_secs(DAY_S - 60);
    h.srv.run_maintenance_once().await;
    assert_eq!(reserved().await, 1_000, "not yet expired");
    h.advance_secs(60);
    h.srv.run_maintenance_once().await;
    assert_eq!(reserved().await, 0);
    assert_eq!(
        counter(
            &h,
            tables::ns_reserved::T,
            tables::ns_reserved::key(&a.id, NS)
        )
        .await,
        0
    );
    assert_eq!(
        counter(
            &h,
            tables::writer_reserved::T,
            tables::writer_reserved::key(&space, &a.id)
        )
        .await,
        0
    );
    let gone = r(&h, move |tx| {
        Ok(!tables::reservation::T.exists(tx, &tables::reservation::key(&rid))?)
    })
    .await;
    assert!(gone);
    assert_eq!(
        ns_used(&h, &a.id, NS).await,
        300,
        "the staged chunk still counts"
    );
}

// ---------------------------------------------------------------------------------------
// Staged chunks, pending manifests, GC
// ---------------------------------------------------------------------------------------

/// spec 10.1 "A staged chunk that no live or pending manifest references is deleted after
/// 7 days" (S-12.1 StagedChunks, S-12.2).
#[tokio::test]
async fn staged_chunk_deleted_after_7_days_spec_10_1() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (c, ci) = chunk(1, 500);
    upload(&h, &s, &space, &[&c]).await;
    advance_days(&h, 6).await;
    assert!(owner_row(&h, a.id, ci).await.is_some());
    assert_eq!(ns_used(&h, &a.id, NS).await, 500);
    h.advance_secs(DAY_S);
    h.srv.run_maintenance_once().await;
    assert!(owner_row(&h, a.id, ci).await.is_none());
    assert_eq!(ns_used(&h, &a.id, NS).await, 0);
    assert_eq!(h.srv.blob_count().await, 0);
    assert_eq!(blob_file(&h, ci).await, None, "the file is deleted");
}

/// spec 10.4 "A pending manifest that is not made live within 7 days is removed and its
/// edges rolled back"; spec 10.4 "MUST NOT be physically deleted until 30 days later".
#[tokio::test]
async fn pending_manifest_expires_after_7_days_spec_10_4() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (c, ci) = chunk(1, 500);
    let (m, mi) = chunk(2, 100);
    upload(&h, &s, &space, &[&c, &m]).await;
    register(&h, &s, &space, &mi, &[ci]).await;
    advance_days(&h, 6).await;
    assert!(mstate_exists(&h, a.id, mi).await);
    assert_eq!(ns_used(&h, &a.id, NS).await, 600);
    advance_days(&h, 1).await;
    assert!(!mstate_exists(&h, a.id, mi).await, "rolled back");
    let row = owner_row(&h, a.id, ci).await.unwrap();
    assert!(row.del_ms.is_some(), "marked for deletion");
    assert_eq!(ns_used(&h, &a.id, NS).await, 0, "marked bytes do not count");
    assert_eq!(blob_file(&h, ci).await, Some(500), "grace period");
    advance_days(&h, 29).await;
    assert_eq!(blob_file(&h, ci).await, Some(500));
    advance_days(&h, 1).await;
    assert_eq!(blob_file(&h, ci).await, None);
    assert_eq!(blob_file(&h, mi).await, None);
    assert_eq!(h.srv.blob_count().await, 0);
}

/// spec 8.5 "Its bytes stop counting against quota at once; the chunks are deleted after
/// the grace period"; spec 10.4 "A new edge within that window clears the mark".
#[tokio::test]
async fn gc_grace_and_revival_spec_10_4() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (c1, i1) = chunk(1, 1_000);
    let (c2, i2) = chunk(2, 2_000);
    let (m, mi) = chunk(3, 100);
    // The ciphertexts are only uploaded once.
    upload(&h, &s, &space, &[&c1, &c2, &m]).await;
    register(&h, &s, &space, &mi, &[i1, i2]).await;
    make_live(&h, a.id, space, mi).await;
    // A live manifest is kept forever.
    advance_days(&h, 40).await;
    assert_eq!(ns_used(&h, &a.id, NS).await, 3_100);
    // Retention removes the last version that references it.
    let (o, sp_, now) = (a.id, space, h.now_ms());
    w(&h, move |tx| {
        unref_manifest(tx, &o, &sp_, &mi, now)?;
        Ok(())
    })
    .await;
    h.srv.run_maintenance_once().await;
    assert_eq!(ns_used(&h, &a.id, NS).await, 0, "uncounted at once");
    advance_days(&h, 29).await;
    // Within the window a new manifest takes an edge to c1: the mark is cleared.
    let s = h.session(&a).await;
    let (m2, mi2) = chunk(4, 90);
    upload(&h, &s, &space, &[&m2]).await;
    register(&h, &s, &space, &mi2, &[i1]).await;
    make_live(&h, a.id, space, mi2).await;
    assert_eq!(owner_row(&h, a.id, i1).await.unwrap().del_ms, None);
    assert_eq!(ns_used(&h, &a.id, NS).await, 1_090);
    advance_days(&h, 2).await;
    assert_eq!(blob_file(&h, i1).await, Some(1_000), "revived");
    assert_eq!(blob_file(&h, i2).await, None, "grace over");
    assert_eq!(blob_file(&h, mi).await, None);
    assert_eq!(blob_file(&h, mi2).await, Some(90));
}

// ---------------------------------------------------------------------------------------
// Retention (spec 8.5, S-9.6)
// ---------------------------------------------------------------------------------------

/// A seeded version record: (seq, kind, manifest, committed_ms, superseded).
type Rec = (u64, &'static str, Option<[u8; 32]>, i64, bool);

/// Writes version records like the commit path (S-9.2 step 12) and references manifests.
async fn seed_versions(h: &H, owner: [u8; 32], space: [u8; 16], node: [u8; 32], recs: Vec<Rec>) {
    let now = h.now_ms();
    w(h, move |tx| {
        fsync_server::domain::retention::touch(tx, &space, now)?;
        for (seq, kind, m, at, superseded) in &recs {
            let vid = [*seq as u8; 32];
            tables::version::T.put(
                tx,
                &tables::version::key(&space, &node, *seq, 0),
                &VersionRow {
                    derivatives: vec![],
                    author: None,
                    kind: kind.to_string(),
                    version_id: vid,
                    parents: vec![],
                    manifest_id: *m,
                    committed_ms: *at,
                    superseded: *superseded,
                },
            )?;
            tables::version_id::T.put(
                tx,
                &tables::version_id::key(&space, &node, &vid),
                &VersionIdRow { seq: *seq, op: 0 },
            )?;
            if let Some(m) = m {
                fsync_server::domain::manifests::ref_manifest(tx, &owner, &space, m)?;
            }
        }
        Ok(())
    })
    .await;
}

async fn version_seqs(h: &H, space: [u8; 16], node: [u8; 32]) -> Vec<u64> {
    r(h, move |tx| {
        let mut p = tables::version::key(&space, &node, 0, 0);
        p.truncate(48);
        let mut buf = Vec::new();
        let rows = tables::version::T.scan_keys(
            tx,
            fsync_server::KeyRange::prefix(&p, &mut buf),
            1000,
            fsync_server::Dir::Asc,
        )?;
        Ok(rows
            .iter()
            .map(|k| tables::version::decode_key(k).unwrap().seq)
            .collect())
    })
    .await
}

/// Uploads and registers a one-edge manifest, returning (manifest id, edge id).
async fn manifest(h: &H, s: &common::Sess, space: [u8; 16], tag: u8) -> ([u8; 32], [u8; 32]) {
    let (c, ci) = chunk(tag, 100 + tag as usize);
    let (m, mi) = chunk(tag.wrapping_add(100), 50 + tag as usize);
    upload(h, s, &space, &[&c, &m]).await;
    register(h, s, &space, &mi, &[ci]).await;
    (mi, ci)
}

/// spec 8.5 protocol default (S-9.6.2): every version for 30 days, then one per UTC day;
/// removing a version drops its manifest when nothing else references it.
#[tokio::test]
async fn retention_protocol_default_spec_8_5() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m1, c1) = manifest(&h, &s, space, 1).await;
    let (m2, _) = manifest(&h, &s, space, 2).await;
    let (m3, _) = manifest(&h, &s, space, 3).await;
    let node = [0x99; 32];
    let now = h.now_ms();
    let day0 = now - now.rem_euclid(86_400_000) + 3_600_000; // 01:00 UTC today
    seed_versions(
        &h,
        a.id,
        space,
        node,
        vec![
            (1, "version", Some(m1), day0, true),
            (2, "version", Some(m2), day0 + 60_000, true),
            (3, "version", Some(m3), day0 + 2 * 86_400_000, false),
        ],
    )
    .await;
    advance_days(&h, 29).await;
    assert_eq!(version_seqs(&h, space, node).await, vec![1, 2, 3]);
    advance_days(&h, 2).await;
    // v1 and v2 share a UTC day in the daily phase: the greatest (seq) survives.
    assert_eq!(version_seqs(&h, space, node).await, vec![2, 3]);
    assert!(!mstate_exists(&h, a.id, m1).await, "manifest dropped");
    assert!(owner_row(&h, a.id, c1).await.unwrap().del_ms.is_some());
    assert!(mstate_exists(&h, a.id, m2).await);
    // Heads are never removed (spec 8.5 MUST), whatever the age.
    advance_days(&h, 3000).await;
    let left = version_seqs(&h, space, node).await;
    assert!(left.contains(&3));
}

/// spec 8.5: deleted nodes stay in the trash 30 days (protocol default), then every
/// record goes.
#[tokio::test]
async fn retention_trash_spec_8_5() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m1, _) = manifest(&h, &s, space, 1).await;
    let node = [0x98; 32];
    let now = h.now_ms();
    seed_versions(
        &h,
        a.id,
        space,
        node,
        vec![
            (1, "version", Some(m1), now, true),
            (2, "tombstone", None, now + 1, false),
        ],
    )
    .await;
    advance_days(&h, 29).await;
    assert_eq!(version_seqs(&h, space, node).await.len(), 2);
    advance_days(&h, 2).await;
    assert!(version_seqs(&h, space, node).await.is_empty());
    assert!(!mstate_exists(&h, a.id, m1).await);
}

/// spec 8.5 "No versions ... that is final": with a verified manifest saying
/// `versions: none`, superseded versions and deleted nodes go at once, even if the
/// instance configures another policy; the commit-path helper prunes immediately.
#[tokio::test]
async fn retention_versions_none_spec_8_5() {
    let cfg = fsync_server::Config {
        retention: Some(fsync_server::config::RetentionConfig {
            versions: fsync_server::config::VersionsConfig::Rules(vec![
                fsync_server::config::VersionRule {
                    keep: fsync_server::config::Keep::All,
                    for_days: None,
                },
            ]),
            trash_days: 365,
        }),
        ..Default::default()
    };
    let h = H::start_with(TestOptions {
        config: Some(cfg),
        ..Default::default()
    })
    .await;
    let ns = "org.example.notes";
    h.srv
        .set_namespace_policy(
            ns,
            &json!({"namespace": ns, "name": "Notes",
                    "retention": {"versions": "none", "trash_days": 0}})
            .to_string(),
        )
        .await;
    let a = h.create_person("owner@example.com").await;
    let s = h.session(&a).await;
    let space = seed_space(&h, &a, ns).await;
    let (m1, _) = manifest(&h, &s, space, 1).await;
    let (m2, _) = manifest(&h, &s, space, 2).await;
    let node = [0x97; 32];
    let now = h.now_ms();
    seed_versions(
        &h,
        a.id,
        space,
        node,
        vec![
            (1, "version", Some(m1), now, true),
            (2, "version", Some(m2), now, false),
        ],
    )
    .await;
    // The commit-path helper (S-9.2 step 12).
    let (o, sp_, t) = (a.id, space, h.now_ms());
    let removed = w(&h, move |tx| {
        Ok(prune_node_versions_none(tx, &o, &sp_, &node, t)?)
    })
    .await;
    assert_eq!(removed, 1);
    assert_eq!(version_seqs(&h, space, node).await, vec![2]);
    // The worker applies the same policy to a deleted node at once.
    let node2 = [0x96; 32];
    seed_versions(
        &h,
        a.id,
        space,
        node2,
        vec![
            (3, "version", None, now, true),
            (4, "tombstone", None, now, false),
        ],
    )
    .await;
    h.srv.run_maintenance_once().await;
    assert!(version_seqs(&h, space, node2).await.is_empty());
    assert_eq!(version_seqs(&h, space, node).await, vec![2]);
    assert!(!mstate_exists(&h, a.id, m1).await);
}

// ---------------------------------------------------------------------------------------
// Truncation (spec 6.7, S-9.7)
// ---------------------------------------------------------------------------------------

struct LogSpace {
    owner: [u8; 32],
    space: [u8; 16],
    device: [u8; 16],
}

/// Ten log batches of 100 bytes each, charged like the commit path (S-9.2 step 14).
async fn seed_log(h: &H, a: &Acct, space: [u8; 16]) -> LogSpace {
    let (o, d, now) = (a.id, a.dev.id, h.now_ms());
    w(h, move |tx| {
        for seq in 1..=10u64 {
            tables::log::T.put(
                tx,
                &tables::log::key(&space, seq),
                &LogRow {
                    head: [seq as u8; 32],
                    committed_ms: now,
                    account_id: o,
                    device_id: d,
                    batch: vec![seq as u8; 100],
                },
            )?;
            tables::log_head::T.put(
                tx,
                &tables::log_head::key(&space, seq),
                &tables::LogHeadRow {
                    head: [seq as u8; 32],
                },
            )?;
        }
        tables::ns_used::T.add(tx, &tables::ns_used::key(&o, NS), 1000)?;
        tables::writer_used::T.add(tx, &tables::writer_used::key(&space, &o), 1000)?;
        let hk = tables::space_head::key(&space);
        let mut head = tables::space_head::T.get(tx, &hk)?.unwrap();
        head.seq = 10;
        tables::space_head::T.put(tx, &hk, &head)?;
        Ok(())
    })
    .await;
    LogSpace {
        owner: o,
        space,
        device: d,
    }
}

async fn checkpoint(h: &H, l: &LogSpace, n: u32, seq: u64, m: [u8; 32]) {
    let (o, s, now) = (l.owner, l.space, h.now_ms());
    w(h, move |tx| {
        tables::checkpoint::T.put(
            tx,
            &tables::checkpoint::key(&s, n),
            &CheckpointRow {
                seq,
                head: [seq as u8; 32],
                manifest_id: m,
                state_hash: [0; 32],
                signed_ms: now,
                released: false,
            },
        )?;
        fsync_server::domain::manifests::ref_manifest(tx, &o, &s, &m)?;
        truncation::touch(tx, &s, now)?;
        Ok(())
    })
    .await;
}

async fn position(h: &H, l: &LogSpace, device: [u8; 16], seq: u64) {
    let (o, s, now) = (l.owner, l.space, h.now_ms());
    w(h, move |tx| {
        Ok(truncation::record_position(tx, &s, &o, &device, seq, now)?)
    })
    .await;
}

async fn log_seqs(h: &H, space: [u8; 16]) -> (Vec<u64>, u64) {
    r(h, move |tx| {
        let p = tables::log::prefix1(&space);
        let mut buf = Vec::new();
        let keys = tables::log::T.scan_keys(
            tx,
            fsync_server::KeyRange::prefix(&p, &mut buf),
            1000,
            fsync_server::Dir::Asc,
        )?;
        let head = tables::space_head::T
            .get(tx, &tables::space_head::key(&space))?
            .unwrap();
        Ok((
            keys.iter()
                .map(|k| tables::log::decode_key(k).unwrap().seq)
                .collect(),
            head.oldest_seq,
        ))
    })
    .await
}

/// spec 6.7 "For 7 days after a checkpoint entry the server MUST keep the log behind
/// it"; then it truncates at or before the checkpoint and the lowest position of active
/// devices; truncated bytes leave usage (SI-20); `log_head` stays.
#[tokio::test]
async fn truncation_window_and_floor_spec_6_7() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m, _) = manifest(&h, &s, space, 1).await;
    let l = seed_log(&h, &a, space).await;
    checkpoint(&h, &l, 4, 6, m).await;
    position(&h, &l, l.device, 9).await;
    let before = ns_used(&h, &a.id, NS).await;
    advance_days(&h, 6).await;
    position(&h, &l, l.device, 9).await;
    assert_eq!(log_seqs(&h, space).await, ((1..=10).collect(), 1));
    advance_days(&h, 1).await;
    assert_eq!(log_seqs(&h, space).await, ((7..=10).collect(), 7));
    assert_eq!(ns_used(&h, &a.id, NS).await, before - 600);
    assert_eq!(
        counter(
            &h,
            tables::writer_used::T,
            tables::writer_used::key(&space, &a.id)
        )
        .await,
        before - 600
    );
    let kept = r(&h, move |tx| {
        Ok(tables::log_head::T.exists(tx, &tables::log_head::key(&space, 1))?)
    })
    .await;
    assert!(kept, "log_head survives truncation");
    // The newest checkpoint stays referenced (S-9.7.3).
    assert!(mstate_exists(&h, a.id, m).await);
}

/// S-9.7.2: a long backlog takes several transactions. A commit waiting for the space goes
/// between two of them, and what it changes counts for the rest.
#[tokio::test]
async fn truncation_lets_waiting_commits_in_between_pages() {
    const N: u64 = 2_500;
    for objection in [false, true] {
        let h = H::start().await;
        let (a, s, space) = setup(&h).await;
        let (m, _) = manifest(&h, &s, space, 1).await;
        let l = seed_log(&h, &a, space).await;
        let (o, d, now) = (l.owner, l.device, h.now_ms());
        w(&h, move |tx| {
            for seq in 1..=N {
                let mut b = batch(vec![op(OpPlain::Meta, 1, 256)]);
                b.sig = CBytes(vec![1; 65]);
                b.set_root();
                b.device_id = DeviceId(d);
                b.device_seq = seq;
                Batch::decode_canonical(&b.to_cbor()).unwrap();
                let row = LogRow {
                    head: [0; 32],
                    committed_ms: now,
                    account_id: o,
                    device_id: d,
                    batch: b.to_cbor(),
                };
                tables::log::T.put(tx, &tables::log::key(&space, seq), &row)?;
                // The row of batch 7 belongs to a later batch and must stay.
                let row = tables::DevbatchRow {
                    seq: if seq == 7 { N + 1 } else { seq },
                    head: [0; 32],
                    batch_hash: [0; 32],
                };
                tables::devbatch::T.put(tx, &tables::devbatch::key(&space, &d, seq), &row)?;
            }
            let hk = tables::space_head::key(&space);
            let mut head = tables::space_head::T.get(tx, &hk)?.unwrap();
            head.seq = N;
            Ok(tables::space_head::T.put(tx, &hk, &head)?)
        })
        .await;
        checkpoint(&h, &l, 4, N, m).await;
        h.advance_secs(8 * DAY_S);

        let state = h.srv.server().state().clone();
        let oldest = || async { log_seqs(&h, space).await.1 };
        let held = state.hub.lock_spaces(&[space]).await;
        let mut truncation = std::pin::pin!(truncate_space(&state, space));
        assert!(futures_util::poll!(&mut truncation).is_pending());
        let spaces = [space];
        let mut commit = std::pin::pin!(state.hub.lock_spaces(&spaces));
        assert!(futures_util::poll!(&mut commit).is_pending());
        drop(held);
        let turn = tokio::select! {
            biased;
            turn = &mut commit => turn,
            _ = &mut truncation => panic!("the commit waited for the whole backlog"),
        };
        assert_eq!(oldest().await, 1_001);
        if objection {
            w(&h, move |tx| {
                let key = tables::objection::key(&space, 4, 9, &o);
                Ok(tables::objection::T.put(tx, &key, &Empty {})?)
            })
            .await;
        }
        drop(turn);
        let deleted = truncation.await.unwrap();
        let left = r(&h, move |tx| {
            let mut buf = Vec::new();
            let prefix = tables::devbatch::prefix1(&space);
            let range = fsync_server::KeyRange::prefix(&prefix, &mut buf);
            let rows = tables::devbatch::T.scan(tx, range, 5_000, fsync_server::Dir::Asc)?;
            Ok(rows.into_iter().map(|(_, row)| row.seq).collect::<Vec<_>>())
        })
        .await;
        let kept = if objection { 1_001 } else { N + 1 };
        assert_eq!((deleted, oldest().await), (kept - 1, kept));
        assert_eq!(left[0], N + 1);
        assert_eq!(left[1..], (kept..=N).collect::<Vec<_>>());
    }
}

/// spec 6.7: "MUST NOT truncate behind a checkpoint that has an objection"; the device
/// floor holds truncation back; devices idle for 90 days do not.
#[tokio::test]
async fn truncation_objection_and_device_floor_spec_6_7() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m, _) = manifest(&h, &s, space, 1).await;
    let l = seed_log(&h, &a, space).await;
    checkpoint(&h, &l, 4, 8, m).await;
    let (sp_, o) = (space, a.id);
    w(&h, move |tx| {
        tables::objection::T.put(tx, &tables::objection::key(&sp_, 4, 9, &o), &Empty {})?;
        Ok(())
    })
    .await;
    position(&h, &l, l.device, 10).await;
    advance_days(&h, 8).await;
    assert_eq!(
        log_seqs(&h, space).await.0.len(),
        10,
        "objection blocks truncation"
    );
    // No request withdraws an objection. Schedule the space as a new checkpoint would.
    let now = h.now_ms();
    w(&h, move |tx| {
        tables::objection::T.delete(tx, &tables::objection::key(&sp_, 4, 9, &o))?;
        truncation::touch(tx, &sp_, now)?;
        Ok(())
    })
    .await;
    // A second device of a member presented seq 3 recently.
    position(&h, &l, [0x42; 16], 3).await;
    h.srv.run_maintenance_once().await;
    assert_eq!(log_seqs(&h, space).await, ((4..=10).collect(), 4));
    // After 90 idle days that device no longer holds the floor.
    position(&h, &l, l.device, 10).await;
    advance_days(&h, 85).await;
    position(&h, &l, l.device, 10).await;
    advance_days(&h, 6).await;
    assert_eq!(log_seqs(&h, space).await, ((9..=10).collect(), 9));
}

/// S-9.7.3: older checkpoints are released once the log behind them is gone, which
/// unreferences their manifests; the newest is retained.
#[tokio::test]
async fn checkpoint_release_s_9_7_3() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m_old, _) = manifest(&h, &s, space, 1).await;
    let (m_new, _) = manifest(&h, &s, space, 2).await;
    let l = seed_log(&h, &a, space).await;
    checkpoint(&h, &l, 3, 2, m_old).await;
    checkpoint(&h, &l, 5, 7, m_new).await;
    position(&h, &l, l.device, 10).await;
    advance_days(&h, 7).await;
    assert_eq!(log_seqs(&h, space).await.1, 8);
    let rows = r(&h, move |tx| {
        Ok((
            tables::checkpoint::T
                .get(tx, &tables::checkpoint::key(&space, 3))?
                .unwrap()
                .released,
            tables::checkpoint::T
                .get(tx, &tables::checkpoint::key(&space, 5))?
                .unwrap()
                .released,
        ))
    })
    .await;
    assert_eq!(rows, (true, false));
    assert!(!mstate_exists(&h, a.id, m_old).await);
    assert!(mstate_exists(&h, a.id, m_new).await);
}

/// S-9.7.2: `truncation.enabled = false` disables truncation.
#[tokio::test]
async fn truncation_disabled() {
    let h = H::start_with(TestOptions {
        truncation: false,
        ..Default::default()
    })
    .await;
    let (a, s, space) = setup(&h).await;
    let (m, _) = manifest(&h, &s, space, 1).await;
    let l = seed_log(&h, &a, space).await;
    checkpoint(&h, &l, 4, 6, m).await;
    advance_days(&h, 10).await;
    assert_eq!(log_seqs(&h, space).await.0.len(), 10);
}

// ---------------------------------------------------------------------------------------
// Over quota (spec 11.4, S-9.5.4)
// ---------------------------------------------------------------------------------------

fn op(plain: OpPlain, node: u8, ct_len: usize) -> OpEnvelope {
    OpEnvelope {
        ct: CBytes(vec![0xAB; ct_len]),
        epoch: 0,
        nonce: [1; 24],
        plain,
        suite: 1,
        version: 1,
        node_tag: NodeTag([node; 32]),
    }
}

fn batch(ops: Vec<OpEnvelope>) -> Batch {
    Batch {
        ops,
        sig: CBytes(vec![]),
        root: Hash32([0; 32]),
        suite: 1,
        seen_seq: 0,
        space_id: SpaceId([0; 16]),
        device_id: DeviceId([0; 16]),
        seen_head: Head([0; 32]),
        account_id: AccountId([0; 32]),
        device_seq: 1,
        keyring_len: 2,
    }
}

fn small_version(node: u8) -> OpEnvelope {
    op(
        OpPlain::Version(VersionPlain {
            parents: vec![],
            edges_hash: EdgesHash([4; 32]),
            version_id: VersionId([5; 32]),
            manifest_id: ManifestId([6; 32]),
        }),
        node,
        512,
    )
}

/// spec 11.4: when over quota, deletes are accepted; other ops under 4 KiB up to 1 MiB
/// per space per day; everything else is `quota_exceeded`. The allowance resets the next
/// UTC day. (Required test of S-9.5.4: with the allowance used up, a delete still
/// commits and any other batch does not.)
#[tokio::test]
async fn over_quota_rules_spec_11_4() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (c, _) = chunk(1, 2_000);
    upload(&h, &s, &space, &[&c]).await;
    let st = h.srv.server().state().clone();
    let check = |b: Batch, len: usize| {
        let st = st.clone();
        let (o, sp_) = (a.id, space);
        async move {
            fsync_server::store::run_read(st.meta.clone(), move |tx| {
                let row = tables::space::T
                    .get(tx, &tables::space::key(&sp_))?
                    .unwrap();
                let now = st.now_ms();
                Ok::<_, fsync_server::ApiError>(batch_quota(&st, tx, &sp_, &row, &o, &b, len, now))
            })
            .await
            .unwrap()
        }
    };
    let normal = batch(vec![small_version(1)]);
    assert_eq!(
        check(normal.clone(), 600).await.unwrap(),
        BatchQuota::Normal
    );
    h.srv.set_account_quota(a.id, 2_000).await; // used == quota: over (SI-44)
    let q = check(normal.clone(), 600).await.unwrap();
    assert!(matches!(q, BatchQuota::Allowance { .. }));
    // Spend the day's allowance.
    let sp_ = space;
    w(&h, move |tx| {
        record_batch_quota(tx, &sp_, q, 1_048_000)?;
        Ok(())
    })
    .await;
    assert_eq!(
        check(normal.clone(), 600)
            .await
            .unwrap_err()
            .code()
            .as_str(),
        "quota_exceeded"
    );
    let delete = batch(vec![
        op(
            OpPlain::Tombstone(TombstonePlain {
                parents: vec![VersionId([2; 32])],
                version_id: VersionId([3; 32]),
            }),
            7,
            256,
        ),
        op(OpPlain::Tree, 7, 256),
    ]);
    assert_eq!(check(delete, 900).await.unwrap(), BatchQuota::Free);
    // An op of 4 KiB or more is never accepted over quota.
    let big = batch(vec![op(OpPlain::Meta, 1, 4096)]);
    assert_eq!(
        check(big, 5000).await.unwrap_err().code().as_str(),
        "quota_exceeded"
    );
    // Next UTC day: a fresh allowance.
    h.advance_secs(DAY_S);
    assert!(matches!(
        check(normal, 600).await.unwrap(),
        BatchQuota::Allowance { .. }
    ));
}

// ---------------------------------------------------------------------------------------
// Purge (S-9.13)
// ---------------------------------------------------------------------------------------

/// S-9.13: 30 days after deletion a space's rows are purged: manifests unreferenced,
/// reservations released, log and keyring bytes uncharged; its chunks are then collected
/// after the GC grace.
#[tokio::test]
async fn purge_after_30_days_s_9_13() {
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m, c) = manifest(&h, &s, space, 1).await;
    make_live(&h, a.id, space, m).await;
    reserve(&h, &s, &space, 5_000).await;
    seed_log(&h, &a, space).await;
    let (sp_, now) = (space, h.now_ms());
    w(&h, move |tx| {
        fsync_server::domain::state::mark_space_tree_deleted(tx, sp_, now)?;
        Ok(())
    })
    .await;
    advance_days(&h, 29).await;
    assert!(
        r(&h, move |tx| Ok(
            tables::space::T.exists(tx, &tables::space::key(&sp_))?
        ))
        .await
    );
    advance_days(&h, 1).await;
    assert!(
        !r(&h, move |tx| Ok(
            tables::space::T.exists(tx, &tables::space::key(&sp_))?
        ))
        .await
    );
    assert_eq!(
        counter(
            &h,
            tables::acct_reserved::T,
            tables::acct_reserved::key(&a.id)
        )
        .await,
        0
    );
    assert_eq!(
        ns_used(&h, &a.id, NS).await,
        0,
        "log bytes and chunks uncounted"
    );
    assert!(!mstate_exists(&h, a.id, m).await);
    let left = r(&h, move |tx| {
        let p = tables::member::prefix1(&sp_);
        let mut buf = Vec::new();
        Ok(tables::member::T
            .scan_keys(
                tx,
                fsync_server::KeyRange::prefix(&p, &mut buf),
                10,
                fsync_server::Dir::Asc,
            )?
            .len()
            + tables::log::T
                .scan_keys(
                    tx,
                    fsync_server::KeyRange::prefix(&tables::log::prefix1(&sp_), &mut Vec::new()),
                    10,
                    fsync_server::Dir::Asc,
                )?
                .len())
    })
    .await;
    assert_eq!(left, 0);
    advance_days(&h, 31).await;
    assert_eq!(blob_file(&h, c).await, None);
    assert_eq!(h.srv.blob_count().await, 0);
}

#[tokio::test]
async fn account_reset_schedules_every_page_then_purges_only_the_reset_owners_spaces() {
    use fsync_server::{Worker, domain::accounts::run_resets};
    let h = H::start().await;
    let (a, _, first) = setup(&h).await;
    let mut owned = vec![first];
    for _ in 0..70 {
        owned.push(seed_space(&h, &a, NS).await);
    }
    let b = h.create_person("other@example.com").await;
    let other = seed_space(&h, &b, NS).await;
    let state = h.srv.server().state();
    // Finish the backfill before submitting the request.
    assert_eq!(run_resets(state).await.unwrap(), 0);
    h.srv.workers.run(Worker::Purge).await.unwrap();
    h.post_json(
        "/v1/me/reset",
        &json!({"id_token":h.srv.issue_id_token("owner@example.com")}),
    )
    .await
    .ok();
    h.advance_secs(7 * DAY_S + 1);
    assert_eq!(run_resets(state).await.unwrap(), 1);
    h.advance_secs(29 * DAY_S);
    assert_eq!(run_resets(state).await.unwrap(), 0);
    h.advance_secs(DAY_S);
    assert_eq!(run_resets(state).await.unwrap(), owned.len() as u64);
    assert_eq!(run_resets(state).await.unwrap(), 0);
    h.advance_secs(30 * DAY_S + 1);
    let report = h.srv.workers.run(Worker::Purge).await.unwrap();
    assert_eq!(report.count(Worker::Purge), owned.len() as u64);
    r(&h, move |tx| {
        for s in &owned {
            assert!(!tables::space::T.exists(tx, s)?);
        }
        assert_eq!(tables::space::T.get(tx, &other)?.unwrap().status, "active");
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn unreadable_deadlines_leave_one_retry_without_stalling_other_work() {
    use fsync_server::{Worker, store::Table};
    let h = H::start().await;
    let (a, s, space) = setup(&h).await;
    let (m, _) = manifest(&h, &s, space, 1).await;
    reserve(&h, &s, &space, 1_000).await;
    h.post_json(
        "/v1/me/reset",
        &json!({"id_token":h.srv.issue_id_token("owner@example.com")}),
    )
    .await
    .ok();
    // A malformed entry sorts first on each queue. The unrelated lease
    // behind the broken session must still expire during housekeeping.
    let bad = [
        (Table::Due, Table::Account.id()),
        (Table::Due, Table::Space.id()),
        (Table::Due, Table::Session.id()),
        (Table::ReservationExpiry, 0),
        (Table::MstatePending, 0),
    ];
    let now = h.now_ms();
    w(&h, move |tx| {
        for (table, key) in bad {
            tx.put(table, &[key], &[])?;
        }
        tables::lease::T.put(
            tx,
            &space,
            &tables::LeaseRow {
                lease_id: "held".into(),
                account_id: a.id,
                device_id: [8; 16],
                expires_ms: now,
            },
        )?;
        Ok(())
    })
    .await;
    h.advance_secs(7 * DAY_S + 1);
    for worker in [
        Worker::Reservations,
        Worker::PendingManifests,
        Worker::Housekeeping,
        Worker::Resets,
    ] {
        assert!(h.srv.workers.run(worker).await.is_err(), "{worker:?}");
    }
    assert_eq!(
        counter(
            &h,
            tables::acct_reserved::T,
            tables::acct_reserved::key(&a.id)
        )
        .await,
        0
    );
    r(&h, move |tx| {
        assert_eq!(
            tables::account::T.get(tx, &a.id)?.unwrap().status,
            tables::AccountStatus::Reset
        );
        assert!(!tables::lease::T.exists(tx, &space)?);
        assert_eq!(
            tx.scan(
                Table::MstatePending,
                fsync_server::KeyRange::all(),
                2,
                fsync_server::Dir::Asc
            )?
            .len(),
            1
        );
        Ok(())
    })
    .await;
    h.srv.workers.run(Worker::ManifestDrops).await.unwrap();
    assert!(!mstate_exists(&h, a.id, m).await);
    h.advance_secs(30 * DAY_S + 1);
    assert!(h.srv.workers.run(Worker::Resets).await.is_err());
    h.advance_secs(30 * DAY_S + 1);
    assert!(h.srv.workers.run(Worker::Purge).await.is_err());
    w(&h, move |tx| {
        assert!(!tables::space::T.exists(tx, &space)?);
        for (table, key) in bad {
            assert!(tx.get(table, &[key])?.is_some());
            tx.delete(table, &[key])?;
        }
        Ok(())
    })
    .await;
    h.srv.workers.run_all_once().await.unwrap();
}
