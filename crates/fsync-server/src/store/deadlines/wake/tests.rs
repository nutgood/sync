use super::*;
use crate::store::SqliteStore;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

const Q: Queue = Queue::Retention;

fn open() -> (tempfile::TempDir, Arc<dyn MetaStore>) {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteStore::open(dir.path().join("db")).unwrap();
    (dir, Arc::new(db))
}

async fn write(
    db: &Arc<dyn MetaStore>,
    f: impl FnMut(&mut dyn WriteTx) -> Result<(), StoreError> + Send + 'static,
) {
    run_write(db.clone(), f).await.unwrap();
}

/// Every record of the index in order.
async fn index(db: &Arc<dyn MetaStore>) -> Vec<(Ms, u8)> {
    super::super::page(db, Q.table(), Ms::MAX - 1)
        .await
        .unwrap()
        .into_iter()
        .map(|d| (d.deadline, d.row[0]))
        .collect()
}

async fn at(db: &Arc<dyn MetaStore>, row: u8) -> Option<Ms> {
    run_read(db.clone(), move |tx| slot(tx, Q, &[row; 16]))
        .await
        .unwrap()
        .map(|s| s.at)
}

#[tokio::test]
async fn a_row_has_one_entry_however_often_it_changes() {
    let (_dir, db) = open();
    write(&db, |tx| {
        hasten(tx, Q, &[1; 16], 5)?;
        touch(tx, Q, &[1; 16], 10)?;
        touch(tx, Q, &[1; 16], 20)?;
        touch(tx, Queue::Truncation, &[1; 16], 7)?;
        touch(tx, Q, &[2; 16], 15)
    })
    .await;
    assert_eq!(index(&db).await, [(10, 1), (15, 2)]);
    write(&db, |tx| settle(tx, Q, &[1; 16], Some(100))).await;
    assert_eq!(index(&db).await, [(15, 2), (100, 1)]);
    write(&db, |tx| hasten(tx, Q, &[1; 16], 50)).await;
    assert_eq!(index(&db).await, [(15, 2), (50, 1)]);
    write(&db, |tx| {
        settle(tx, Q, &[1; 16], None)?;
        settle(tx, Q, &[2; 16], None)
    })
    .await;
    assert!(index(&db).await.is_empty());
    assert_eq!(at(&db, 1).await, None);
    // Queues do not share slots.
    let other = run_read(db, |tx| slot(tx, Queue::Truncation, &[1; 16])).await;
    assert_eq!(other.unwrap().unwrap().at, 7);
}

#[tokio::test]
async fn a_repeated_restart_invalidates_the_running_evaluation() {
    let (_dir, db) = open();
    write(&db, |tx| {
        restart(tx, Q, &[1; 16], 10)?;
        let task = Task {
            queue: Q,
            row: vec![1; 16],
            slot: slot(tx, Q, &[1; 16])?.unwrap(),
        };
        assert!(task.current(tx)?);
        restart(tx, Q, &[1; 16], 10)?;
        assert!(!task.current(tx)?);
        Ok(())
    })
    .await;
    assert_eq!(index(&db).await, [(10, 1)]);
}

#[tokio::test]
async fn failures_are_deferred_with_backoff_and_do_not_stop_the_rest() {
    let (_dir, db) = open();
    // More than one page, with failures and leftovers in front.
    let total = super::super::PAGE as u32 + 40;
    write(&db, move |tx| {
        for i in 0..total {
            let row = [&[0; 12], i.to_be_bytes().as_slice()].concat();
            touch(tx, Q, &row, 10)?;
        }
        // Neither names a slot of the same time.
        tx.put(Table::Due, &key(Q.table(), &[0xee; 16], 5), &[])?;
        touch(tx, Q, &[0xdd; 16], 6)?;
        tx.put(Table::Due, &Q.slot_key(&[0xdd; 16]), b"damaged")
    })
    .await;
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let broken = Arc::new(AtomicBool::new(true));
    let run = |now: Ms| {
        let (db, seen, broken) = (db.clone(), seen.clone(), broken.clone());
        async move {
            drain(
                &db.clone(),
                Q,
                now,
                || now,
                |task| {
                    let (db, seen, broken) = (db.clone(), seen.clone(), broken.clone());
                    async move {
                        let i = u32::from_be_bytes(task.row[12..].try_into().unwrap());
                        let first = seen.lock().unwrap().insert(i);
                        assert!(first, "visited twice");
                        if i < 5 && broken.load(Relaxed) {
                            return Err(ApiError::internal("broken space"));
                        }
                        run_write(db, move |tx| {
                            // Still busy. Due again at once, but not in this run.
                            settle(tx, Q, &task.row, (i == 7).then_some(now + 1))
                        })
                        .await?;
                        Ok(())
                    }
                },
            )
            .await
        }
    };
    assert_eq!(run(10).await.unwrap(), 5);
    assert_eq!(seen.lock().unwrap().len(), total as usize);
    let left = |db: Arc<dyn MetaStore>| async move {
        let page = super::super::page(&db, Q.table(), Ms::MAX - 1)
            .await
            .unwrap();
        page.iter()
            .map(|d| (d.deadline, d.row[15]))
            .collect::<Vec<_>>()
    };
    let retry = 10 + RETRY_MIN;
    let deferred = |at: Ms| (0..5).map(move |i| (at, i));
    let expect: Vec<_> = [(11, 7)].into_iter().chain(deferred(retry)).collect();
    assert_eq!(left(db.clone()).await, expect);
    seen.lock().unwrap().clear();
    assert_eq!(run(retry - 1).await.unwrap(), 0);
    assert_eq!(*seen.lock().unwrap(), BTreeSet::from([7]));
    // The second failure waits twice as long.
    write(&db, |tx| {
        settle(tx, Q, &[&[0; 12][..], &7u32.to_be_bytes()].concat(), None)
    })
    .await;
    seen.lock().unwrap().clear();
    assert_eq!(run(retry).await.unwrap(), 5);
    let retry = retry + 2 * RETRY_MIN;
    assert_eq!(left(db.clone()).await, deferred(retry).collect::<Vec<_>>());
    // New work is not held back by earlier failures.
    write(&db, move |tx| touch(tx, Q, &[0; 16], retry - 1)).await;
    broken.store(false, Relaxed);
    seen.lock().unwrap().clear();
    assert_eq!(run(retry - 1).await.unwrap(), 0);
    assert_eq!(*seen.lock().unwrap(), BTreeSet::from([0]));
    seen.lock().unwrap().clear();
    assert_eq!(run(retry).await.unwrap(), 0);
    assert!(left(db).await.is_empty());
    assert_eq!((backoff(1), backoff(u32::MAX)), (RETRY_MIN, RETRY_MAX));
}

#[tokio::test]
async fn an_outage_ends_the_run_early() {
    let (_dir, db) = open();
    write(&db, |tx| {
        for i in 0..200u8 {
            touch(tx, Q, &[i; 16], 10)?;
        }
        Ok(())
    })
    .await;
    let calls = std::cell::Cell::new(0);
    let result = drain(
        &db,
        Q,
        10,
        || 10,
        |_| {
            calls.set(calls.get() + 1);
            async { Err(ApiError::unavailable()) }
        },
    )
    .await;
    assert!(result.is_err());
    assert!((OUTAGE as usize..OUTAGE as usize + 2 * PARALLEL).contains(&calls.get()));
    assert_eq!(index(&db).await.len(), 200, "nothing is lost");
}

/// Rows of one byte. 1 matches, 0 does not.
async fn seed(db: &Arc<dyn MetaStore>, spaces: u16, rows: u16) {
    write(db, move |tx| {
        for s in 0..spaces {
            for r in 0..rows {
                let mut k = [0; 18];
                k[..2].copy_from_slice(&s.to_be_bytes());
                k[16..].copy_from_slice(&r.to_be_bytes());
                tx.put(Table::Version, &k, &[u8::from(s % 3 == 0 && r > 0)])?;
            }
        }
        Ok(())
    })
    .await;
}

async fn swept(db: &Arc<dyn MetaStore>, tag: u8, now: Ms) -> bool {
    sweep(
        db,
        Q,
        Table::Version,
        [tag; 16],
        now,
        |v| v == [1],
        move |_, _| Ok(Some(now)),
    )
    .await
    .unwrap()
}

async fn count(db: &Arc<dyn MetaStore>) -> usize {
    index(db).await.len()
}

async fn clear(db: &Arc<dyn MetaStore>) {
    write(db, |tx| {
        let start = [Q.table().id()];
        tx.delete_range(Table::Due, KeyRange::prefix(&start, &mut Vec::new()))?;
        tx.delete_range(
            Table::Due,
            KeyRange::prefix(&[0, start[0], 0], &mut Vec::new()),
        )
    })
    .await;
}

#[tokio::test]
async fn sweeps_resume_restart_for_a_new_tag_and_repeat_as_an_audit() {
    let (_dir, db) = open();
    // Several pages, also within single spaces.
    seed(&db, 150, 50).await;
    assert!(swept(&db, 1, 1_000).await);
    assert_eq!(count(&db).await, 50);
    clear(&db).await;
    assert!(!swept(&db, 1, 1_000 + AUDIT - 1).await, "already finished");
    assert_eq!(count(&db).await, 0);
    assert!(swept(&db, 1, 1_000 + AUDIT).await);
    assert_eq!(count(&db).await, 50);
    clear(&db).await;
    assert!(swept(&db, 2, 1_001 + AUDIT).await, "another policy");
    assert_eq!(count(&db).await, 50);
    clear(&db).await;
    // Stopped after space 75. Everything before it is done.
    let mut after = vec![0; 18];
    after[1] = 75;
    after[16] = 0xff;
    let progress = Sweep {
        tag: [2; 16],
        finished: None,
        after,
    };
    write(&db, move |tx| {
        tx.put(Table::Due, &[0, Q.table().id()], &progress.encode())
    })
    .await;
    assert!(!swept(&db, 2, 2_000).await, "not the whole table");
    assert_eq!(count(&db).await, 24);
}

#[tokio::test]
async fn reconciling_writes_only_missing_or_late_slots() {
    let (_dir, db) = open();
    write(&db, |tx| {
        for (row, at) in [(1, 90), (2, 300), (3, 200), (4, 200)] {
            touch(tx, Q, &[row; 16], at)?;
        }
        Ok(())
    })
    .await;
    let rows = (1..=7).map(|i| [i; 16]).collect();
    reconcile(&db, Q, rows, 100, |_, s| {
        Ok(match s[0] {
            // 4 and 6 have nothing to do, but only 4 has a slot. It is left alone.
            4 | 6 => None,
            7 => return Err(StoreError::corrupt(Table::Version, "test")),
            _ => Some(200),
        })
    })
    .await
    .unwrap();
    let expect = [(90, 1), (100, 2), (100, 5), (100, 7), (200, 3), (200, 4)];
    assert_eq!(index(&db).await, expect);
}

#[tokio::test]
async fn unreadable_due_key_does_not_hide_work() {
    let (_dir, db) = open();
    let bad = [Q.table().id()];
    write(&db, move |tx| {
        tx.put(Table::Due, &bad, &[])?;
        touch(tx, Q, &[9; 16], 10)
    })
    .await;
    let failures = drain(
        &db,
        Q,
        10,
        || 10,
        |task| {
            let db = db.clone();
            async move {
                run_write(db, move |tx| settle(tx, Q, &task.row, None)).await?;
                Ok(())
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(failures, 1);
    assert_eq!(at(&db, 9).await, None);
    assert!(
        run_read(db, move |tx| tx.get(Table::Due, &bad))
            .await
            .unwrap()
            .is_some()
    );
}
