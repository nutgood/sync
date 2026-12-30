//! Group writers already waiting for the one SQLite connection. No timer,
//! new worker or weaker WAL setting. Each blocking caller contributes one
//! request. The first in each group gets the lock and picks up its peers.
//! Results go back to their own threads only after the outer commit.
use super::{SqliteStore, StoreError, WriteTx, map_err};
use crate::store::{WriteCall, WriteOutcome};
use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Mutex, mpsc},
};

const LIMIT: usize = 32;
type Status = Result<(), StoreError>;

trait Request: Send {
    fn invoke(&mut self, tx: &mut dyn WriteTx) -> Status;
    fn complete(self: Box<Self>, status: Status);
}

struct Pending<C> {
    call: C,
    reply: mpsc::SyncSender<(C, Status)>,
}

impl<T, E, F> Request for Pending<WriteCall<T, E, F>>
where
    T: Send,
    E: From<StoreError> + Send,
    F: FnMut(&mut dyn WriteTx) -> Result<T, E> + Send,
{
    fn invoke(&mut self, tx: &mut dyn WriteTx) -> Status {
        self.call.apply(tx)
    }

    fn complete(self: Box<Self>, status: Status) {
        let _ = self.reply.send((self.call, status));
    }
}

fn panicked() -> StoreError {
    StoreError::Backend("SQLite write callback panicked".into())
}

#[derive(Default)]
pub(super) struct Queue(Mutex<VecDeque<Box<dyn Request>>>);

impl SqliteStore {
    pub(in crate::store) fn submit<T, E, F>(
        &self,
        call: WriteCall<T, E, F>,
    ) -> (F, WriteOutcome<T, E>)
    where
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
        F: FnMut(&mut dyn WriteTx) -> Result<T, E> + Send + 'static,
    {
        let (reply, result) = mpsc::sync_channel(1);
        // Each drainer removes exactly LIMIT requests or empties the
        // queue. Thus every request has a drainer, whatever the order
        // in which they acquire the writer lock. Waiting threads bound
        // queue length. No blocking while the queue mutex is held.
        let drain = {
            let mut pending = self.pending.0.lock().unwrap_or_else(|p| p.into_inner());
            let first = pending.len().is_multiple_of(LIMIT);
            pending.push_back(Box::new(Pending { call, reply }));
            first
        };
        if drain {
            self.drain_group();
        }
        let (call, status) = result.recv().expect("SQLite group writer stopped");
        call.outcome(status)
    }

    fn drain_group(&self) {
        let conn = self.lock_writer();
        let mut batch = {
            let mut pending = self.pending.0.lock().unwrap_or_else(|p| p.into_inner());
            let n = pending.len().min(LIMIT);
            pending.drain(..n).collect::<Vec<_>>()
        };
        if batch.len() == 1 {
            let mut only = batch.pop().unwrap();
            // With a long queue this can be another thread's request. Its panic must
            // not take away the result of our own, possibly committed, write.
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.write_locked(&conn, &mut |tx| only.invoke(tx))
            }))
            .unwrap_or_else(|_| Err(panicked()));
            drop(conn);
            only.complete(result);
            return;
        }
        let mut statuses = Vec::with_capacity(batch.len());
        let commit = self.write_locked(&conn, &mut |_| {
            statuses.clear();
            for request in &mut batch {
                conn.execute_batch("SAVEPOINT request").map_err(map_err)?;
                // A fresh transaction view isolates sticky statement errors.
                // A callback panic must not strand the other callers.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    Self::invoke(&conn, &mut |tx| request.invoke(tx))
                }))
                .unwrap_or_else(|_| Err(panicked()));
                if result.is_err() {
                    conn.execute_batch("ROLLBACK TO request").map_err(map_err)?;
                }
                conn.execute_batch("RELEASE request").map_err(map_err)?;
                statuses.push(result);
            }
            Ok(())
        });
        drop(conn);
        // On any failed savepoint or commit, no result derived from the
        // rolled back transaction (including a domain error) can escape.
        match commit {
            Ok(()) => {
                for (request, status) in batch.into_iter().zip(statuses) {
                    request.complete(status);
                }
            }
            Err(error) => {
                for request in batch {
                    request.complete(Err(error.clone()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MetaStore, Table};
    use std::{
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    fn db() -> (tempfile::TempDir, Arc<SqliteStore>) {
        let dir = tempfile::tempdir().unwrap();
        let db = SqliteStore::open(dir.path().join("meta.sqlite3")).unwrap();
        (dir, Arc::new(db))
    }

    fn read(db: &SqliteStore) -> i64 {
        let mut value = 0;
        db.read(&mut |tx| {
            value = tx.counter(Table::NsUsed, b"x")?;
            Ok(())
        })
        .unwrap();
        value
    }

    // Call with the writer held. Queue in a known order before releasing
    // it so these checks don't depend on OS scheduling or a sleep.
    fn enqueue(
        db: &Arc<SqliteStore>,
        f: impl FnMut(&mut dyn WriteTx) -> Status + Send + 'static,
    ) -> thread::JoinHandle<Status> {
        let n = db.pending.0.lock().unwrap().len();
        let store = db.clone();
        let handle = thread::spawn(move || {
            match store
                .submit(WriteCall {
                    f,
                    ok: None,
                    err: None,
                })
                .1
            {
                WriteOutcome::Done(res) => res,
                WriteOutcome::Conflict { .. } => Err(StoreError::Conflict),
            }
        });
        let start = Instant::now();
        while db.pending.0.lock().unwrap().len() == n {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::yield_now();
        }
        handle
    }

    #[test]
    fn queued_writes_are_isolated_and_wait_for_commit() {
        let (_dir, db) = db();
        let conn = db.lock_writer();
        let first = enqueue(&db, |tx| tx.add(Table::NsUsed, b"x", 1));
        let rejected = enqueue(&db, |tx| {
            tx.add(Table::NsUsed, b"x", 10)?;
            Err(StoreError::Superseded)
        });
        let failed = enqueue(&db, |tx| {
            tx.add(Table::NsUsed, b"x", 100)?;
            let _ = tx.add(Table::Host, b"x", 1);
            Ok(())
        });
        let panic = enqueue(&db, |tx| {
            tx.add(Table::NsUsed, b"x", 1000)?;
            panic!("aborted callback")
        });
        let (started, wait) = mpsc::sync_channel(1);
        let (resume, paused) = mpsc::sync_channel(1);
        let last = enqueue(&db, move |tx| {
            started.send(tx.counter(Table::NsUsed, b"x")?).unwrap();
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            tx.add(Table::NsUsed, b"x", 2)
        });
        drop(conn);
        assert_eq!(wait.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        assert_eq!(read(&db), 0);
        assert!(!first.is_finished() && !rejected.is_finished());
        resume.send(()).unwrap();
        first.join().unwrap().unwrap();
        assert!(matches!(
            rejected.join().unwrap(),
            Err(StoreError::Superseded)
        ));
        assert!(matches!(failed.join().unwrap(), Err(StoreError::WrongKind)));
        assert!(matches!(panic.join().unwrap(), Err(StoreError::Backend(_))));
        last.join().unwrap().unwrap();
        assert_eq!(read(&db), 3);
    }

    #[test]
    fn failed_commit_discards_the_entire_group() {
        let (_dir, db) = db();
        let conn = db.lock_writer();
        // This constraint fails only at COMMIT, after both callbacks have
        // returned success and released their savepoints.
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
            CREATE TABLE parent(id INTEGER PRIMARY KEY);
            CREATE TABLE child(id INTEGER REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER invalid_child AFTER INSERT ON host BEGIN
                INSERT INTO child VALUES(1);
            END;",
        )
        .unwrap();
        let first = enqueue(&db, |tx| tx.add(Table::NsUsed, b"x", 7));
        let second = enqueue(&db, |tx| tx.put(Table::Host, b"row", b"value"));
        drop(conn);
        assert!(matches!(first.join().unwrap(), Err(StoreError::Backend(_))));
        assert!(matches!(
            second.join().unwrap(),
            Err(StoreError::Backend(_))
        ));
        assert_eq!(read(&db), 0);
        db.write(&mut |tx| tx.add(Table::NsUsed, b"x", 5)).unwrap();
        assert_eq!(read(&db), 5);
    }

    #[test]
    fn a_lone_panicking_request_cannot_take_down_the_thread_that_runs_it() {
        let (_dir, db) = db();
        let conn = db.lock_writer();
        // Two threads drain this queue in either order. The second one finds only the
        // last request, which is not necessarily its own.
        let mut jobs = (0..LIMIT)
            .map(|_| enqueue(&db, |tx| tx.add(Table::NsUsed, b"x", 1)))
            .collect::<Vec<_>>();
        let last = enqueue(&db, |tx| {
            tx.add(Table::NsUsed, b"x", 1000)?;
            panic!("aborted callback")
        });
        drop(conn);
        assert!(matches!(last.join().unwrap(), Err(StoreError::Backend(_))));
        for job in jobs.drain(..) {
            job.join().unwrap().unwrap();
        }
        assert_eq!(read(&db), LIMIT as i64);
        db.write(&mut |tx| tx.add(Table::NsUsed, b"x", 1)).unwrap();
        assert_eq!(read(&db), LIMIT as i64 + 1);
    }

    #[test]
    fn multiple_full_groups_and_a_tail_all_drain() {
        let (_dir, db) = db();
        let conn = db.lock_writer();
        let jobs = (0..LIMIT * 2 + 3)
            .map(|_| enqueue(&db, |tx| tx.add(Table::NsUsed, b"x", 1)))
            .collect::<Vec<_>>();
        drop(conn);
        for job in jobs {
            job.join().unwrap().unwrap();
        }
        assert_eq!(read(&db), (LIMIT * 2 + 3) as i64);
        assert!(db.pending.0.lock().unwrap().is_empty());
    }
}
