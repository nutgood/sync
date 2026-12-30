use super::*;
use crate::testing::{TestOptions, TestServer};
use bytes::Bytes;
use std::time::Duration;

const OWNER: Account = [12; 32];
const ID: Space = [34; 16];

async fn setup(count: u8, corrupt: bool) -> (TestServer, TestOptions, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pool");
    std::fs::create_dir(&path).unwrap();
    let config = dir.path().join("storage.toml");
    std::fs::write(
        &config,
        format!("[pools.archive]\ndriver='filesystem'\nroot={path:?}\nmount='local'\n"),
    )
    .unwrap();
    let opts = TestOptions {
        config: Some(Config {
            storage_file: Some(config),
            ..Default::default()
        }),
        ..Default::default()
    };
    let server = TestServer::start(opts.clone()).await;
    let state = server.server().state();
    let mut ids = vec![];
    for i in 0..count {
        let chunk = fsync_crypto::chunk::chunk_id(&[i; 10]);
        ids.push(chunk);
        state
            .blobs
            .put(
                BlobKey(chunk),
                Bytes::from(vec![if corrupt { 222 } else { i }; 10]),
            )
            .await
            .unwrap();
    }
    run_write(state.meta.clone(), move |tx| {
        t::account::T.put(
            tx,
            &t::account::key(&OWNER),
            &t::AccountRow {
                kind: t::AccountKind::Person,
                owner: None,
                issuer: "test".into(),
                subject: "test".into(),
                email: String::new(),
                email_verified: false,
                unverified_email: None,
                plan: "test".into(),
                created_ms: 1,
                status: t::AccountStatus::Active,
                reset_requested_ms: None,
                reset_effective_ms: None,
                prior_reset_ms: None,
                master_blob: vec![],
                master_blob_updated_ms: 1,
                quota_override: None,
            },
        )?;
        t::space::T.put(
            tx,
            &t::space::key(&ID),
            &t::SpaceRow {
                confidentiality: Confidentiality::Plaintext,
                namespace: "test".into(),
                owner: OWNER,
                parent: None,
                region: "default".into(),
                status: "active".into(),
                created_ms: 1,
                deleted_ms: None,
                min_suite: 1,
            },
        )?;
        t::space_by_owner::T.put(tx, &t::space_by_owner::key(&OWNER, &ID), &t::Empty {})?;
        for id in &ids {
            t::blob::T.put(
                tx,
                &t::blob::key(id),
                &BlobRow {
                    size: 10,
                    object: None,
                    placement: None,
                    owners: 1,
                },
            )?;
            t::space_chunk::T.put(tx, &t::space_chunk::key(&ID, id), &t::Empty {})?;
            t::owner_chunk::T.put(
                tx,
                &t::owner_chunk::key(&OWNER, id),
                &t::OwnerChunkRow {
                    space_id: ID,
                    size: 10,
                    namespace: "test".into(),
                    writer: OWNER,
                    staged_ms: 1,
                    del_ms: None,
                },
            )?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    (server, opts, dir)
}

async fn progress(st: &AppState) -> Progress {
    let state = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let mut page = state
            .pools
            .account(tx, state.cfg.spaces, OWNER, None, state.now_ms())?;
        assert_eq!(page.spaces.len(), 1);
        Ok::<_, ControlError>(page.spaces.remove(0).operation.unwrap())
    })
    .await
    .unwrap()
}

async fn request(st: &AppState, revision: Option<String>, cmd: Change) -> Result<(), ControlError> {
    st.check_storage_move(OWNER, ID, revision.as_deref(), &cmd)
        .await?;
    let state = st.clone();
    run_write(st.meta.clone(), move |tx| {
        state
            .pools
            .change(tx, OWNER, ID, revision.as_deref(), &cmd, state.now_ms())?;
        Ok(())
    })
    .await
}

async fn review(st: &AppState) -> Progress {
    let target = Assignment {
        pool: "archive".into(),
        layout: Layout::Managed,
    };
    request(
        st,
        None,
        Change::Review {
            destination: Some(target),
        },
    )
    .await
    .unwrap();
    run(st).await.unwrap();
    let report = progress(st).await;
    assert_eq!(report.stage, Stage::Ready);
    assert!(report.source.is_none());
    assert_eq!(report.reviewed_bytes, report.planned_bytes);
    report
}

async fn start(st: &AppState) -> Progress {
    let report = review(st).await;
    request(st, Some(report.revision.clone()), Change::Start)
        .await
        .unwrap();
    assert!(matches!(
        request(st, Some(report.revision), Change::Start).await,
        Err(ControlError::Stale)
    ));
    progress(st).await
}

async fn claim(st: &AppState) -> Claim {
    let now = st.now_ms();
    let shared = st.blobs.shared();
    let Step::Transfer(page) = run_write(st.meta.clone(), move |tx| prepare(tx, now, shared))
        .await
        .unwrap()
    else {
        panic!("did not claim work")
    };
    page
}

#[tokio::test]
async fn paused_and_expired_workers_cannot_publish_even_after_a_restart() {
    let (server, mut opts, _dir) = setup(200, false).await;
    let st = server.server().state();
    let active = start(st).await;
    assert_eq!(active.planned_bytes, 2000);
    let late = claim(st).await;
    transfer(st, &late).await.unwrap();
    request(st, Some(active.revision), Change::Pause)
        .await
        .unwrap();
    let paused = progress(st).await;
    assert_eq!(paused.stage, Stage::Paused);
    assert_eq!(run(st).await.unwrap(), 0);
    request(st, Some(paused.revision), Change::Resume)
        .await
        .unwrap();
    let now = st.now_ms();
    assert_eq!(
        run_write(st.meta.clone(), move |tx| finish(tx, &late, now, None))
            .await
            .unwrap(),
        0
    );
    let abandoned = claim(st).await;
    transfer(st, &abandoned).await.unwrap();
    assert_eq!(run(st).await.unwrap(), 0);
    opts.initial_offset_ms = LEASE + 1000;
    let server = server.restart(opts).await.unwrap();
    let st = server.server().state();
    assert_eq!(run(st).await.unwrap(), 200);
    let now = st.now_ms();
    assert_eq!(
        run_write(st.meta.clone(), move |tx| finish(tx, &abandoned, now, None))
            .await
            .unwrap(),
        0
    );
    let done = progress(st).await;
    assert_eq!(done.stage, Stage::Complete);
    assert_eq!(done.copied_bytes, 2000);
    server.workers.run(Worker::BlobDeletes).await.unwrap();
    let id = fsync_crypto::chunk::chunk_id(&[0; 10]);
    assert_eq!(st.blobs.len(BlobKey(id)).await.unwrap(), Some(10));
    server
        .clock
        .advance(Duration::from_millis(objects::RECOVERY_WINDOW as u64 + 100));
    server.workers.run(Worker::BlobDeletes).await.unwrap();
    assert_eq!(st.blobs.len(BlobKey(id)).await.unwrap(), None);
    let live = run_read(st.meta.clone(), move |tx| {
        t::blob::T.get(tx, &t::blob::key(&id))
    })
    .await
    .unwrap()
    .unwrap();
    let pool = st.pools.resolve(live.placement.unwrap()).unwrap();
    assert_eq!(
        &pool
            .get_range(BlobKey(live.object.unwrap()), 0, 10)
            .await
            .unwrap()[..],
        &[0; 10]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn a_broken_source_is_reported_without_switching_the_live_generation() {
    let (server, _, _dir) = setup(1, true).await;
    let st = server.server().state();
    start(st).await;
    assert_eq!(run(st).await.unwrap(), 0);
    let report = progress(st).await;
    assert_eq!(report.stage, Stage::Failed);
    assert_eq!(
        report.problem.as_deref(),
        Some("Source integrity check failed.")
    );
    let id = fsync_crypto::chunk::chunk_id(&[0; 10]);
    let live = run_read(st.meta.clone(), move |tx| {
        t::blob::T.get(tx, &t::blob::key(&id))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(live.placement.is_none() && live.object.is_none());
    st.blobs.delete(BlobKey(id)).await.unwrap();
    st.blobs.put(BlobKey(id), vec![0; 10].into()).await.unwrap();
    request(st, Some(report.revision), Change::Resume)
        .await
        .unwrap();
    assert_eq!(run(st).await.unwrap(), 1);
    assert_eq!(progress(st).await.stage, Stage::Complete);
    server.shutdown().await;
}

async fn binding(st: &AppState) -> Option<Assignment> {
    run_read(st.meta.clone(), |tx| get(tx, BINDING, &ID))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_pool_lost_after_review_does_not_receive_new_writes() {
    let (server, _, dir) = setup(1, false).await;
    let st = server.server().state();
    let report = review(st).await;
    let path = dir.path().join("pool");
    let detached = dir.path().join("offline");
    std::fs::rename(&path, &detached).unwrap();
    // The periodic status still says available. Starting must check again.
    assert!(st.pools.list().all(|pool| pool.available));
    assert!(matches!(
        request(st, Some(report.revision.clone()), Change::Start).await,
        Err(ControlError::Invalid(_))
    ));
    assert_eq!(binding(st).await, None);
    assert_eq!(progress(st).await.stage, Stage::Ready);
    std::fs::rename(&detached, &path).unwrap();
    request(st, Some(report.revision), Change::Start)
        .await
        .unwrap();
    assert_eq!(binding(st).await, report.destination);
    server.shutdown().await;
}

#[tokio::test]
async fn reverse_a_partial_move_to_local_files_while_the_new_pool_is_offline() {
    let (server, _, dir) = setup(15, false).await;
    let st = server.server().state();
    let active = start(st).await;
    let first = claim(st).await;
    transfer(st, &first).await.unwrap();
    let chunks = first
        .items
        .iter()
        .map(|item| item.chunk)
        .collect::<Vec<_>>();
    let now = st.now_ms();
    assert_eq!(
        run_write(st.meta.clone(), move |tx| finish(tx, &first, now, None))
            .await
            .unwrap(),
        BATCH as u64
    );
    // Clean up the installation copies and require actual data movement back.
    server
        .clock
        .advance(Duration::from_millis(objects::RECOVERY_WINDOW as u64 + 100));
    server.workers.run(Worker::BlobDeletes).await.unwrap();
    for &id in &chunks {
        assert_eq!(st.blobs.len(BlobKey(id)).await.unwrap(), None);
    }
    let late = claim(st).await;
    transfer(st, &late).await.unwrap();
    request(st, Some(active.revision), Change::Pause)
        .await
        .unwrap();
    let paused = progress(st).await;
    let path = dir.path().join("pool");
    let detached = dir.path().join("offline");
    std::fs::rename(&path, &detached).unwrap();
    let reverse = Change::Reverse {
        head: None,
        published: None,
    };
    request(st, Some(paused.revision.clone()), reverse.clone())
        .await
        .unwrap();
    assert!(matches!(
        request(st, Some(paused.revision), reverse).await,
        Err(ControlError::Stale)
    ));
    assert_eq!(binding(st).await, None);
    let now = st.now_ms();
    assert_eq!(
        run_write(st.meta.clone(), move |tx| finish(tx, &late, now, None))
            .await
            .unwrap(),
        0
    );
    assert_eq!(run(st).await.unwrap(), 0);
    let failed = progress(st).await;
    assert!(failed.returning);
    assert_eq!(failed.stage, Stage::Failed);
    assert_eq!(binding(st).await, None);
    std::fs::rename(&detached, &path).unwrap();
    request(st, Some(failed.revision), Change::Resume)
        .await
        .unwrap();
    assert_eq!(run(st).await.unwrap(), BATCH as u64);
    assert_eq!(progress(st).await.stage, Stage::Complete);
    // The retirement queue must spare the now-live content-addressed files.
    server.clock.advance(Duration::from_millis(
        (objects::RECOVERY_WINDOW + crate::DAY) as u64 + 100,
    ));
    server.workers.run(Worker::BlobDeletes).await.unwrap();
    for id in chunks {
        let row = run_read(st.meta.clone(), move |tx| {
            t::blob::T.get(tx, &t::blob::key(&id))
        })
        .await
        .unwrap()
        .unwrap();
        assert!(row.placement.is_none() && row.object.is_none());
        let bytes = st.blobs.get_range(BlobKey(id), 0, 10).await.unwrap();
        assert_eq!(fsync_crypto::chunk::chunk_id(&bytes), id);
    }
    server.shutdown().await;
}

/// An earlier trip from local storage to the pool and back can leave a
/// deadline behind. It must not release a later move's recovery copy.
#[tokio::test]
async fn an_earlier_deadline_cannot_shorten_a_second_moves_recovery_window() {
    let (server, _, _dir) = setup(1, false).await;
    let st = server.server().state();
    let chunk = fsync_crypto::chunk::chunk_id(&[0; 10]);
    let now = st.now_ms();
    run_write(st.meta.clone(), move |tx| {
        tx.put(
            Table::Host,
            &queue_key(OLD_FILE, now + crate::DAY, &chunk),
            &[1],
        )?;
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    start(st).await;
    assert_eq!(run(st).await.unwrap(), 1);
    assert_eq!(progress(st).await.stage, Stage::Complete);
    server
        .clock
        .advance(Duration::from_millis((crate::DAY + 1) as u64));
    server.workers.run(Worker::BlobDeletes).await.unwrap();
    assert_eq!(st.blobs.len(BlobKey(chunk)).await.unwrap(), Some(10));
    server
        .clock
        .advance(Duration::from_millis(objects::RECOVERY_WINDOW as u64));
    server.workers.run(Worker::BlobDeletes).await.unwrap();
    assert_eq!(st.blobs.len(BlobKey(chunk)).await.unwrap(), None);
    server.shutdown().await;
}
