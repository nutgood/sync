//! Advisory, owner-only migration check. Never run recovery, expire
//! uploads, reconcile the catalog or copy history as a side effect.
use super::{
    ApiError, ApiResult, AppState, Catalog, Mount, ROOT, Reply, SessionCtx,
    error::{Fault, Result},
    paths::{self, Stamp},
};
use fsync_proto::filesystem::{Kind, MigrationReview};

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

impl Mount {
    pub(super) async fn review_migration(
        &self,
        state: &AppState,
        session: &SessionCtx,
    ) -> ApiResult<Reply> {
        // A long traversal holds the library lock for at most one directory
        // at a time. Normal reads and writes can proceed between steps.
        let mut scan = Scan::default();
        loop {
            let (next, done) = self
                .with_slot(state, session, move |slot| {
                    let db = slot.current.as_ref().ok_or(Fault::Offline)?;
                    let done = scan.step(db)?;
                    Ok((scan, done))
                })
                .await?;
            if done {
                if state.now_ms() >= session.expires_ms {
                    return Err(ApiError::unauthorized());
                }
                return Ok(next.reply());
            }
            scan = next;
        }
    }
}
