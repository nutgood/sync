use super::*;
use crate::domain::manifests::delete_owner_row;
use crate::store::tables::{BlobRow, ReservationRow};
use crate::{BlobStore, FsBlobStore, MetaStore, SqliteStore, run_read};
use bytes::Bytes;
use std::sync::Arc;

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
        let intent = Intent::new(now).unwrap();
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
