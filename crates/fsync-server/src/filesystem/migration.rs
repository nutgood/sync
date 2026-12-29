//! Advisory, owner-only migration check. Never run recovery, expire
//! uploads, reconcile the catalog or copy history as a side effect.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use fsync_proto::filesystem::{Kind, MigrationReview};
use tokio::sync::{Mutex, watch};

use super::{
    Catalog, ROOT, Reply, Slot,
    error::{Fault, Result},
    paths::{self, Stamp},
};

/// Answer well before a client or a proxy gives up on the request.
pub(super) const WAIT: Duration = Duration::from_secs(10);
/// Stop walking for an owner who left, and never hand out an old result.
const ABANDONED: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Scan {
    review: MigrationReview,
    cursor: Option<u64>,
    todo: Vec<(u64, usize, usize)>,
}

impl Scan {
    fn step(&mut self, db: &Catalog) -> Result<bool> {
        db.mounted()?;
        let head = db.cursor()?;
        match self.cursor {
            Some(start) if start != head => {
                // Don't describe a mixture of index revisions as a clean scan.
                self.review.changed = true;
                self.todo.clear();
            }
            None => {
                self.cursor = Some(head);
                self.todo.push((ROOT, 0, 0));
            }
            _ => {}
        }
        if let Some((parent, depth, length)) = self.todo.pop() {
            self.directory(db, parent, depth, length)?;
            if !self.todo.is_empty() {
                return Ok(false);
            }
        }
        let count = |sql: &str| db.db.query_row(sql, [], |r| r.get::<_, u64>(0));
        let review = &mut self.review;
        review.readers = db.info.readers.len() as u64;
        review.editors = db.info.editors.len() as u64;
        review.versions = count(
            "SELECT count(*) FROM versions v JOIN items i ON i.id=v.node WHERE v.version<>i.version",
        )?;
        review.trash = count("SELECT count(*) FROM items WHERE deleted IS NOT NULL")?;
        review.uploads = count("SELECT count(*) FROM uploads WHERE receipt IS NULL")?;
        review.pending = count(
            "SELECT (SELECT count(*) FROM pending) +
            (SELECT count(*) FROM displaced) + (SELECT count(*) FROM quarantine) +
            (SELECT count(*) FROM reclaim)",
        )?;
        db.mounted()?;
        Ok(true)
    }

    fn directory(&mut self, db: &Catalog, parent: u64, depth: usize, length: usize) -> Result<()> {
        let dir = db.directory(parent)?;
        let before = Stamp::require(&dir)?;
        let (names, skipped) = paths::list(&dir)?;
        self.review.unsupported += skipped;
        let mut count = 0;
        for name in names {
            if db.info.ignored(&name) {
                self.review.ignored += 1;
                continue;
            }
            let path_len = length + name.len();
            if depth >= 256 || path_len > 4096 {
                self.review.unsupported += 1;
                continue;
            }
            let Some(stamp) = paths::current(&dir, &name)? else {
                self.review.unsupported += 1;
                continue;
            };
            let Some(item) = db.named(parent, &name)? else {
                self.review.changed = true;
                continue;
            };
            count += 1;
            if !item.stamp.matches_identity(&stamp) {
                self.review.changed = true;
                continue;
            }
            if stamp.kind == Kind::Folder {
                self.review.folders += 1;
                self.todo.push((item.entry.node, depth + 1, path_len + 1));
            } else {
                self.review.changed |= stamp != item.stamp;
                self.review.files += 1;
                self.review.bytes = self
                    .review
                    .bytes
                    .checked_add(stamp.size)
                    .ok_or(Fault::Full)?;
            }
        }
        let indexed: u64 = db.db.query_row(
            "SELECT count(*) FROM items WHERE parent=? AND deleted IS NULL AND NOT unsupported",
            [parent],
            |row| row.get(0),
        )?;
        self.review.changed |= indexed != count || before != Stamp::require(&dir)?;
        Ok(())
    }

    fn reply(self) -> Reply {
        Reply::Migration {
            blocked: self.review.blocked(),
            review: self.review,
            running: false,
        }
    }
}

impl Catalog {
    pub(super) fn review_migration(&self) -> Result<Reply> {
        let mut scan = Scan::default();
        while !scan.step(self)? {}
        Ok(scan.reply())
    }
}

/// One walk per library, independent of the request which started it. A
/// large tree takes longer than any single request may wait, and a retry
/// must join the walk instead of starting over.
#[derive(Default)]
pub(super) struct Reviews(std::sync::Mutex<Option<Job>>);

struct Job {
    asked: Arc<std::sync::Mutex<Instant>>,
    state: watch::Receiver<State>,
}

#[derive(Default)]
struct State {
    seen: MigrationReview,
    done: Option<Finished>,
}

struct Finished {
    at: Instant,
    result: std::sync::Mutex<Result<Reply>>,
    delivered: AtomicBool,
}
impl Finished {
    /// Everyone who waited for this walk gets its result. A request sent
    /// afterwards wants a fresh one.
    fn deliver(&self) -> Result<Reply> {
        self.delivered.store(true, Ordering::Relaxed);
        let mut result = self.result.lock().unwrap();
        match &*result {
            Ok(reply) => Ok(reply.clone()),
            Err(_) => std::mem::replace(&mut *result, Err(Fault::Offline)),
        }
    }
    fn usable(&self) -> bool {
        self.at.elapsed() < ABANDONED && !self.delivered.load(Ordering::Relaxed)
    }
}

impl Reviews {
    /// The caller has already checked that the user owns the library.
    pub(super) async fn poll(&self, catalog: &Arc<Mutex<Slot>>, wait: Duration) -> Result<Reply> {
        let mut state = {
            let mut job = self.0.lock().unwrap();
            let current = job.as_ref().filter(|job| {
                // A closed channel without a result is a worker which stopped.
                let state = job.state.borrow();
                match &state.done {
                    Some(finished) => finished.usable(),
                    None => job.state.has_changed().is_ok(),
                }
            });
            if let Some(job) = current {
                *job.asked.lock().unwrap() = Instant::now();
                job.state.clone()
            } else {
                let (send, state) = watch::channel(State::default());
                let asked = Arc::new(std::sync::Mutex::new(Instant::now()));
                tokio::spawn(walk(Arc::downgrade(catalog), asked.clone(), send));
                *job = Some(Job {
                    asked,
                    state: state.clone(),
                });
                state
            }
        };
        let progress = state.clone();
        match tokio::time::timeout(wait, state.wait_for(|s| s.done.is_some())).await {
            Ok(Ok(state)) => match &state.done {
                Some(finished) => finished.deliver(),
                None => Err(Fault::Offline),
            },
            Ok(Err(_)) => Err(Fault::Offline),
            // An older client knows only the summary. Partial totals must
            // read as a blocker, never as a clean library.
            Err(_) => Ok(Reply::Migration {
                review: MigrationReview {
                    changed: true,
                    ..progress.borrow().seen.clone()
                },
                blocked: true,
                running: true,
            }),
        }
    }
}

async fn walk(
    catalog: Weak<Mutex<Slot>>,
    asked: Arc<std::sync::Mutex<Instant>>,
    state: watch::Sender<State>,
) {
    // Hold the library lock for at most one directory at a time. Normal
    // reads and writes proceed between steps.
    let mut scan = Scan::default();
    let result = loop {
        if asked.lock().unwrap().elapsed() > ABANDONED {
            return;
        }
        let Some(catalog) = catalog.upgrade() else {
            return;
        };
        let slot = catalog.lock_owned().await;
        let step = tokio::task::spawn_blocking(move || {
            let db = slot.current.as_ref().ok_or(Fault::Offline)?;
            let done = scan.step(db)?;
            Ok::<_, Fault>((scan, done))
        })
        .await
        .unwrap_or(Err(Fault::Offline));
        match step {
            Ok((finished, true)) => break Ok(finished.reply()),
            Ok((next, false)) => {
                state.send_modify(|s| s.seen = next.review.clone());
                scan = next;
            }
            Err(e) => break Err(e),
        }
    };
    let finished = Finished {
        at: Instant::now(),
        result: std::sync::Mutex::new(result),
        delivered: AtomicBool::new(false),
    };
    state.send_modify(|s| s.done = Some(finished));
}
