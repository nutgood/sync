use super::*;
use crate::blob::{BlobError, BoxFut};
use crate::domain::manifests::delete_owner_row;
use crate::store::tables::{BlobRow, ReservationRow};
use crate::{BlobStore, FsBlobStore, MetaStore, SqliteStore, run_read};
use bytes::Bytes;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Barrier, Notify};

const OWNER: [u8; 32] = [0x27; 32];
const ID: [u8; 32] = [0x63; 32];
const DATA: &[u8] = b"ciphertext";
struct Fixture {
    _dir: tempfile::TempDir,
    meta: Arc<dyn MetaStore>,
    store: Arc<dyn BlobStore>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let meta = Arc::new(SqliteStore::open(dir.path().join("meta")).unwrap());
        let store = Arc::new(FsBlobStore::open(dir.path().join("objects")).await.unwrap());
        Self {
            _dir: dir,
            meta,
            store,
        }
    }

    async fn upload(&self, now: Ms) -> Intent {
        let intent = Intent::new(now, None).unwrap();
        run_write(self.meta.clone(), move |tx| {
            tables::reservation::T.put(
                tx,
                &tables::reservation::key(&hex::encode(intent.object)),
                &ReservationRow {
                    space_id: [1; 16],
                    writer: OWNER,
                    owner: OWNER,
                    namespace: "files".into(),
                    bytes: DATA.len() as u64,
                    consumed: 0,
                    expires_ms: Ms::MAX,
                },
            )?;
            intent.save(tx)
        })
        .await
        .unwrap();
        self.store
            .put(BlobKey(intent.object), Bytes::from_static(DATA))
            .await
            .unwrap();
        intent
    }

    async fn publish(&self, intent: Intent, now: Ms) -> ApiResult<()> {
        run_write(self.meta.clone(), move |tx| {
            let ctx = StageCtx {
                placement: None,
                reservation_id: hex::encode(intent.object),
                space_id: [1; 16],
                writer: OWNER,
            };
            intent.publish(tx, &ctx, &ID, DATA.len() as u64, now)
        })
        .await
    }

    async fn current(&self) -> Option<BlobRow> {
        run_read(self.meta.clone(), |tx| {
            tables::blob::T.get(tx, &tables::blob::key(&ID))
        })
        .await
        .unwrap()
    }

    async fn gc(&self, now: Ms) -> u64 {
        reap(self.meta.clone(), self.store.clone(), now)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn two_puts_publish_only_one_object_and_charge_once() {
    let f = Fixture::new().await;
    let a = f.upload(5).await;
    let b = f.upload(5).await;
    let (x, y) = tokio::join!(f.publish(a, 10), f.publish(b, 10));
    x.unwrap();
    y.unwrap();
    let blob = f.current().await.unwrap();
    assert_eq!(blob.owners, 1);
    assert_eq!(f.gc(a.deadline - 1).await, 0);
    assert_eq!(f.gc(a.deadline).await, 1);
    let live = blob.object.unwrap();
    assert!(live == a.object || live == b.object);
    for key in [a.object, b.object] {
        assert_eq!(
            f.store.len(BlobKey(key)).await.unwrap(),
            (key == live).then_some(DATA.len() as u64)
        );
    }
    assert_eq!(f.gc(a.deadline + 1).await, 0);
}

#[tokio::test]
async fn reaper_fences_slow_writer_and_retries_after_crash() {
    let f = Fixture::new().await;
    let a = f.upload(4).await;
    assert!(f.publish(a, a.deadline).await.is_err());
    run_write(f.meta.clone(), move |tx| {
        fence(tx, &object_reap::key(a.deadline, &a.object))
    })
    .await
    .unwrap();
    // A replica with an inaccurate clock cannot claim an expired write.
    assert!(f.publish(a, 8).await.is_err());
    f.store.delete(BlobKey(a.object)).await.unwrap();
    assert_eq!(f.gc(a.deadline).await, 1);
    assert!(f.current().await.is_none());
    assert!(f.publish(a, 9).await.is_err());
}

#[tokio::test]
async fn old_delete_never_removes_reuploaded_ciphertext() {
    let f = Fixture::new().await;
    let a = f.upload(1).await;
    f.publish(a, 2).await.unwrap();
    run_write(f.meta.clone(), move |tx| {
        delete_owner_row(tx, &OWNER, &ID, 4)
    })
    .await
    .unwrap();
    assert!(f.current().await.is_none());
    let b = f.upload(5).await;
    f.publish(b, 6).await.unwrap();
    assert_ne!(a.object, b.object);
    assert_eq!(f.gc(RECOVERY_WINDOW + 3).await, 0);
    assert_eq!(f.gc(RECOVERY_WINDOW + 4).await, 1);
    assert_eq!(f.store.len(BlobKey(a.object)).await.unwrap(), None);
    let object = f.current().await.unwrap().object.unwrap();
    assert_eq!(object, b.object);
    assert_eq!(
        f.store
            .get_range(BlobKey(object), 0, DATA.len() as u64)
            .await
            .unwrap(),
        DATA
    );
}

#[tokio::test]
async fn delayed_put_is_requeued_but_ambiguous_success_stays_live() {
    let f = Fixture::new().await;
    let late = f.upload(1).await;
    assert_eq!(f.gc(late.deadline).await, 1);
    f.store
        .put(BlobKey(late.object), Bytes::from_static(DATA))
        .await
        .unwrap();
    let live = f.upload(2 * DAY).await;
    f.publish(live, 2 * DAY + 1).await.unwrap();
    run_write(f.meta.clone(), move |tx| {
        late.abandon(tx, &ID, 3 * DAY)?;
        live.abandon(tx, &ID, 3 * DAY)
    })
    .await
    .unwrap();
    assert_eq!(f.gc(3 * DAY + RECOVERY_WINDOW).await, 1);
    assert_eq!(f.store.len(BlobKey(late.object)).await.unwrap(), None);
    assert_eq!(
        f.store.len(BlobKey(live.object)).await.unwrap(),
        Some(DATA.len() as u64)
    );
}

type Deleted<'a> = BoxFut<'a, Result<(), BlobError>>;

/// Decides the outcome of each DELETE and counts the calls.
struct Faulty<F> {
    store: Arc<dyn BlobStore>,
    calls: AtomicUsize,
    fault: F,
}

impl<F: Fn([u8; 32]) -> Deleted<'static> + Send + Sync + 'static> BlobStore for Faulty<F> {
    fn put(&self, key: BlobKey, data: Bytes) -> Deleted<'_> {
        self.store.put(key, data)
    }
    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        self.store.get_range(key, offset, len)
    }
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        self.store.len(key)
    }
    fn delete(&self, key: BlobKey) -> Deleted<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let fault = (self.fault)(key.0);
        Box::pin(async move {
            fault.await?;
            self.store.delete(key).await
        })
    }
}

fn faulty<F>(f: &Fixture, fault: F) -> Arc<Faulty<F>>
where
    F: Fn([u8; 32]) -> Deleted<'static>,
{
    Arc::new(Faulty {
        store: f.store.clone(),
        calls: AtomicUsize::new(0),
        fault,
    })
}

fn outcome(ok: bool) -> Deleted<'static> {
    Box::pin(async move {
        if ok {
            Ok(())
        } else {
            Err(BlobError::Unavailable("deleting ciphertext"))
        }
    })
}

fn poisoned(object: [u8; 32]) -> bool {
    object[0] == 0
}

impl Fixture {
    /// Retired records in deadline order, the poisoned ones first.
    async fn queue(&self, poison: u32, healthy: u32) {
        run_write(self.meta.clone(), move |tx| {
            for i in 0..poison + healthy {
                let mut object = [1; 32];
                object[0] = u8::from(i >= poison);
                object[1..5].copy_from_slice(&i.to_be_bytes());
                let row = ObjectReapRow {
                    placement: None,
                    pending: false,
                    attempts: 0,
                };
                object_reap::T.put(tx, &object_reap::key(1 + Ms::from(i), &object), &row)?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    }

    async fn queued(&self) -> Vec<(Ms, [u8; 32], ObjectReapRow)> {
        run_read(self.meta.clone(), |tx| {
            object_reap::T
                .scan(tx, crate::KeyRange::all(), 10_000, crate::Dir::Asc)?
                .into_iter()
                .map(|(key, row)| {
                    let key = object_reap::decode_key(&key)?;
                    Ok::<_, StoreError>((key.after_ms, key.object, row))
                })
                .collect()
        })
        .await
        .unwrap()
    }
}

const NOW: Ms = DAY;

#[tokio::test]
async fn failing_objects_do_not_block_healthy_ones() {
    for poison in [1, 127, 128, 129, 400] {
        let f = Fixture::new().await;
        f.queue(poison, 1000).await;
        let store = faulty(&f, |object| outcome(!poisoned(object)));
        // The failure stays visible to the scheduler.
        assert!(reap(f.meta.clone(), store.clone(), NOW).await.is_err());
        let left = f.queued().await;
        assert_eq!(left.len(), poison as usize);
        for (after, object, row) in left {
            assert!(poisoned(object));
            assert!(after >= NOW + RETRY_MIN);
            assert_eq!((row.pending, row.attempts), (false, 1));
        }
        assert_eq!(store.calls.load(Ordering::SeqCst), poison as usize + 1000);
        // Nothing is due until the backoff ends.
        assert_eq!(reap(f.meta.clone(), store.clone(), NOW).await.unwrap(), 0);
        assert_eq!(store.calls.load(Ordering::SeqCst), poison as usize + 1000);
    }
}

#[tokio::test]
async fn transient_failures_recover_after_the_backoff() {
    let f = Fixture::new().await;
    f.queue(0, 1000).await;
    let store = faulty(&f, |object| outcome(object[4] % 10 != 0));
    assert!(reap(f.meta.clone(), store, NOW).await.is_err());
    let left = f.queued().await;
    assert!(!left.is_empty());
    let due = left.last().unwrap().0;
    assert_eq!(f.gc(due).await, left.len() as u64);
    assert!(f.queued().await.is_empty());
}

#[tokio::test]
async fn outage_bounds_each_run_and_loses_nothing() {
    const TOTAL: usize = 3000;
    let limit = PAGE * FAILED_PAGES as usize;
    let f = Fixture::new().await;
    f.queue(0, TOTAL as u32).await;
    let store = faulty(&f, |_| outcome(false));
    for run in 1..=2 {
        assert!(reap(f.meta.clone(), store.clone(), NOW).await.is_err());
        assert_eq!(store.calls.load(Ordering::SeqCst), run * limit);
        let left = f.queued().await;
        assert_eq!(left.len(), TOTAL);
        let tried = left.iter().filter(|(_, _, row)| row.attempts == 1);
        assert_eq!(tried.count(), run * limit);
    }
    // Records that were not tried need no backoff after recovery.
    assert_eq!(f.gc(NOW).await, (TOTAL - 2 * limit) as u64);
    let due = f.queued().await.last().unwrap().0;
    assert_eq!(f.gc(due).await, 2 * limit as u64);
    assert!(f.queued().await.is_empty());
}

#[tokio::test]
async fn hanging_deletes_time_out_and_end_the_run() {
    let f = Fixture::new().await;
    f.queue(0, 200).await;
    let store = faulty(&f, |_| Box::pin(std::future::pending()));
    let limits = Limits {
        delete: Duration::from_millis(5),
        failing: Duration::from_millis(20),
    };
    let pools = crate::pools::Pools::default();
    let run = reap_within(f.meta.clone(), store.clone(), NOW, limits, &pools);
    assert!(run.await.is_err());
    // Eight rounds of concurrent timeouts exceed the limit in one page.
    assert_eq!(store.calls.load(Ordering::SeqCst), PAGE);
    let left = f.queued().await;
    assert_eq!(left.len(), 200);
    let tried = left.iter().filter(|(_, _, row)| row.attempts == 1);
    assert_eq!(tried.count(), PAGE);
}

#[tokio::test]
async fn backoff_grows_to_a_limit() {
    assert_eq!(backoff(1), RETRY_MIN);
    assert_eq!(backoff(2), 2 * RETRY_MIN);
    assert_eq!(backoff(u32::MAX), RETRY_MAX);
    let f = Fixture::new().await;
    f.queue(1, 0).await;
    let store = faulty(&f, |_| outcome(false));
    let mut now = NOW;
    for attempt in 1..=12 {
        assert!(reap(f.meta.clone(), store.clone(), now).await.is_err());
        let (after, _, row) = f.queued().await[0];
        assert_eq!(row.attempts, attempt);
        assert!(after >= now + backoff(attempt));
        now = after;
    }
    assert_eq!(f.gc(now).await, 1);
}

#[tokio::test]
async fn late_failure_does_not_restore_a_completed_delete() {
    let f = Fixture::new().await;
    f.queue(1, 0).await;
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (s, r) = (started.clone(), resume.clone());
    let store = faulty(&f, move |_| {
        let (s, r) = (s.clone(), r.clone());
        Box::pin(async move {
            s.notify_one();
            r.notified().await;
            outcome(false).await
        })
    });
    let slow = tokio::spawn(reap(f.meta.clone(), store, NOW));
    started.notified().await;
    assert_eq!(f.gc(NOW).await, 1);
    resume.notify_one();
    assert!(slow.await.unwrap().is_err());
    assert!(f.queued().await.is_empty());
}

#[tokio::test]
async fn concurrent_failures_keep_one_record() {
    let f = Fixture::new().await;
    f.queue(1, 0).await;
    let both = Arc::new(Barrier::new(2));
    let store = faulty(&f, move |_| {
        let both = both.clone();
        Box::pin(async move {
            both.wait().await;
            outcome(false).await
        })
    });
    let (a, b) = tokio::join!(
        reap(f.meta.clone(), store.clone(), NOW),
        reap(f.meta.clone(), store.clone(), NOW)
    );
    assert!(a.is_err() && b.is_err());
    let left = f.queued().await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].2.attempts, 1);
}

/// The database needs to have no due deletions of its own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
async fn postgres_reapers_share_a_failing_queue() {
    let cfg = crate::DatabaseConfig {
        url_file: Some(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                .unwrap()
                .into(),
        ),
        ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
        ..Default::default()
    };
    let mut f = Fixture::new().await;
    f.meta = tokio::task::spawn_blocking(move || crate::PostgresStore::open(&cfg).unwrap())
        .await
        .map(Arc::new)
        .unwrap();
    f.queue(300, 1000).await;
    let store = faulty(&f, |object| outcome(!poisoned(object)));
    let run = || tokio::spawn(reap(f.meta.clone(), store.clone(), NOW));
    let (a, b, c) = tokio::join!(run(), run(), run());
    let failed = [a, b, c].into_iter().filter(|run| match run.as_ref() {
        Ok(result) => result.is_err(),
        Err(panic) => panic!("{panic}"),
    });
    assert!(failed.count() > 0);
    let left = f.queued().await;
    assert_eq!(left.len(), 300);
    assert!(
        left.iter()
            .all(|(_, object, row)| { poisoned(*object) && row.attempts == 1 })
    );
    let due = left.last().unwrap().0;
    assert_eq!(f.gc(due).await, 300);
    assert!(f.queued().await.is_empty());
}

#[tokio::test]
async fn cancelled_run_keeps_its_records() {
    let f = Fixture::new().await;
    f.queue(0, 200).await;
    let started = Arc::new(Notify::new());
    let s = started.clone();
    let store = faulty(&f, move |_| {
        s.notify_one();
        Box::pin(std::future::pending())
    });
    let task = tokio::spawn(reap(f.meta.clone(), store, NOW));
    started.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(f.queued().await.len(), 200);
    assert_eq!(f.gc(NOW).await, 200);
}

#[tokio::test]
async fn deferred_upload_can_never_be_published() {
    let f = Fixture::new().await;
    let late = f.upload(1).await;
    let store = faulty(&f, |_| outcome(false));
    assert!(reap(f.meta.clone(), store, late.deadline).await.is_err());
    // Even a writer with a slow clock finds its intent gone.
    assert!(f.publish(late, 2).await.is_err());
    assert!(f.current().await.is_none());
    run_write(f.meta.clone(), move |tx| late.abandon(tx, &ID, DAY))
        .await
        .unwrap();
    let due = f.queued().await[0].0;
    assert_eq!(f.gc(due).await, 1);
    assert_eq!(f.store.len(BlobKey(late.object)).await.unwrap(), None);
    // The late writer queued a second DELETE in case its PUT arrives now.
    assert_eq!(f.gc(DAY + RECOVERY_WINDOW).await, 1);
    assert!(f.queued().await.is_empty());
}

#[test]
fn records_without_attempts_remain_valid() {
    // {"pending": true}, as written by earlier releases.
    let old = b"\xa1\x67pending\xf5";
    let row: ObjectReapRow = tables::decode_row(object_reap::TABLE, old).unwrap();
    assert_eq!((row.pending, row.attempts), (true, 0));
    assert_eq!(tables::encode_row(object_reap::TABLE, &row).unwrap(), old);
}

#[tokio::test]
async fn upload_published_between_selection_and_fence_survives() {
    let f = Fixture::new().await;
    let intent = f.upload(0).await;
    let key = object_reap::key(intent.deadline, &intent.object);
    let page = run_read(f.meta.clone(), move |tx| {
        let bytes = tx.get(object_reap::TABLE, &key)?.unwrap();
        Ok::<_, StoreError>(vec![(key.clone(), bytes)])
    })
    .await
    .unwrap();
    f.publish(intent, 1).await.unwrap();
    let (ready, damaged) = fence_page(&f.meta, &page).await.unwrap();
    assert!(ready.is_empty());
    assert_eq!(damaged, 0);
    assert_eq!(f.current().await.unwrap().object, Some(intent.object));
    assert_eq!(
        f.store.len(BlobKey(intent.object)).await.unwrap(),
        Some(DATA.len() as u64)
    );
}

struct Bulk {
    calls: AtomicUsize,
    stall: bool,
}

impl BlobStore for Bulk {
    fn put(&self, _: BlobKey, _: Bytes) -> Deleted<'_> {
        unreachable!()
    }
    fn get_range(&self, _: BlobKey, _: u64, _: u64) -> BoxFut<'_, Result<Bytes, BlobError>> {
        unreachable!()
    }
    fn len(&self, _: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        unreachable!()
    }
    fn delete(&self, _: BlobKey) -> Deleted<'_> {
        unreachable!()
    }
    fn bulk_delete(&self) -> Option<&dyn crate::blob::BulkDelete> {
        Some(self)
    }
}

impl crate::blob::BulkDelete for Bulk {
    fn delete_many(&self, keys: Vec<BlobKey>) -> BoxFut<'_, Vec<BlobKey>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(!keys.is_empty() && keys.len() <= BULK_REQUEST);
        Box::pin(async move {
            if self.stall {
                std::future::pending::<()>().await;
            }
            // Partial reply, reverse order, extra and duplicate successes.
            let mut ok: Vec<_> = keys.into_iter().rev().filter(|k| !poisoned(k.0)).collect();
            ok.extend([BlobKey([8; 32]), BlobKey([8; 32])]);
            ok
        })
    }
}

#[tokio::test]
async fn partial_batch_replies_defer_only_missing_keys() {
    let f = Fixture::new().await;
    f.queue(10, 1000).await;
    let store = Arc::new(Bulk {
        calls: AtomicUsize::new(0),
        stall: false,
    });
    assert!(reap(f.meta.clone(), store.clone(), NOW).await.is_err());
    assert_eq!(
        store.calls.load(Ordering::SeqCst),
        1010usize.div_ceil(BULK_REQUEST)
    );
    let remaining = f.queued().await;
    assert_eq!(remaining.len(), 10);
    for (at, object, row) in remaining {
        assert!(poisoned(object) && !row.pending);
        assert!(at >= NOW + RETRY_MIN);
        assert_eq!(row.attempts, 1);
    }
    assert_eq!(f.gc(NOW + DAY).await, 10);
}

#[tokio::test]
async fn timed_out_batch_retains_every_unconfirmed_key() {
    let f = Fixture::new().await;
    f.queue(0, 10).await;
    let store = Arc::new(Bulk {
        calls: AtomicUsize::new(0),
        stall: true,
    });
    let limits = Limits {
        delete: Duration::from_millis(5),
        ..LIMITS
    };
    assert!(
        reap_within(
            f.meta.clone(),
            store,
            NOW,
            limits,
            &crate::pools::Pools::default()
        )
        .await
        .is_err()
    );
    assert_eq!(f.gc(NOW).await, 0);
    assert_eq!(f.gc(NOW + DAY).await, 10);
}

#[tokio::test]
async fn unreadable_delete_records_are_neither_executed_nor_lost() {
    let f = Fixture::new().await;
    f.queue(0, 400).await;
    let damaged = object_reap::key(0, &[9; 32]);
    let key = damaged.clone();
    run_write(f.meta.clone(), move |tx| {
        tx.put(object_reap::TABLE, &[0], &[])?;
        tx.put(object_reap::TABLE, &key, &[0xff])
    })
    .await
    .unwrap();
    let store = faulty(&f, |_| outcome(true));
    assert!(reap(f.meta.clone(), store.clone(), NOW).await.is_err());
    assert_eq!(store.calls.load(Ordering::SeqCst), 400);
    run_write(f.meta.clone(), move |tx| {
        assert_eq!(tx.get(object_reap::TABLE, &[0])?, Some(vec![]));
        assert_eq!(tx.get(object_reap::TABLE, &damaged)?, Some(vec![0xff]));
        tx.delete(object_reap::TABLE, &[0])?;
        tx.delete(object_reap::TABLE, &damaged)
    })
    .await
    .unwrap();
    assert!(f.queued().await.is_empty());
}
