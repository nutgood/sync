//! Split interactive copies into planning, private I/O and publication.
//! A reservation lives only on the original catalog connection. Its durable
//! reclaim record survives a process exit. The final action still checks
//! the device, receipt, upload, revisions and inode stamps from scratch.
use std::fs::File;
use std::sync::Arc;

use fsync_proto::filesystem::{Action, History, Kind, Reply, Target};
use rusqlite::params;
use tokio::sync::Mutex;

use super::catalog::Catalog;
use super::error::{Fault, Result};
use super::paths::{self, Stamp};
use super::receipts::Ticket;
use super::uploads::Principal;
use super::{Mount, Slot};
use crate::auth::SessionCtx;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

// Keep the small-file path to a single scheduling turn.
const LARGE: u64 = 1024 * 1024;

struct Copy {
    from: File,
    stamp: Stamp,
    to: File,
    key: String,
    history: bool,
    // The bytes are retained elsewhere, so the operation can do without.
    optional: bool,
}

struct Original {
    target: Target,
    stamp: Stamp,
    object: String,
}

#[derive(Default)]
pub(super) struct Ready {
    original: Option<Original>,
    pub incoming: Option<(Stamp, String)>,
    pub restored: Option<(String, Stamp)>,
}

impl Ready {
    pub(super) fn protect(&mut self, db: &Catalog) -> Result<()> {
        if let Some(old) = self.original.take() {
            let (item, _) = db.live(old.target)?;
            if item.stamp != old.stamp {
                return Err(Fault::Conflict);
            }
            if !item.entry.recoverable {
                db.record(item.entry.node, item.entry.version, &old.object, &old.stamp)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Copies {
    jobs: Vec<Copy>,
    ready: Ready,
}

impl Copies {
    fn add(
        &mut self,
        db: &Catalog,
        source: &File,
        expected: &Stamp,
        history: bool,
    ) -> Result<String> {
        let (kind, to) = if history {
            ("object", &db.dirs.objects)
        } else {
            ("work", &db.dirs.work)
        };
        let key = db.allocate(kind)?;
        self.jobs.push(Copy {
            from: source.try_clone()?,
            stamp: expected.clone(),
            to: to.try_clone()?,
            key: key.clone(),
            history,
            optional: false,
        });
        Ok(key)
    }

    fn protect(&mut self, db: &Catalog, target: Target) -> Result<()> {
        let item = db.matching(target)?;
        if item.entry.deleted.is_some()
            || item.entry.kind != Kind::File
            || item.entry.recoverable
            || item.stamp.size < LARGE
        {
            return Ok(());
        }
        let (item, dir) = db.live(target)?;
        let from = paths::regular(&dir, &item.entry.name, &item.stamp)?;
        let object = self.add(db, &from, &item.stamp, true)?;
        self.ready.original = Some(Original {
            target,
            stamp: item.stamp,
            object,
        });
        Ok(())
    }

    fn reserve(&self, db: &Catalog) -> Result<()> {
        let mut work = 0u64;
        let mut history = 0u64;
        for j in &self.jobs {
            if j.history {
                history = history.saturating_add(j.stamp.size);
            } else {
                work = work.saturating_add(j.stamp.size);
            }
        }
        if history > 0 {
            db.reserve_copy(history)?;
        }
        db.require_free(
            work.saturating_add(history)
                .saturating_add(db.copying()?)
                .saturating_add(db.working()?),
        )?;
        db.atomic(|| {
            for j in &self.jobs {
                db.db.execute(
                    "INSERT INTO transferring(key,history,size) VALUES(?,?,?)",
                    params![j.key, j.history, j.stamp.size],
                )?;
            }
            Ok(())
        })
    }

    pub(super) fn plan(db: &Catalog, user: &Principal, request: &Action) -> Result<Option<Self>> {
        let mut copies = Self::default();
        let full = db.info.history == History::Full;
        match request {
            Action::Finish { upload, copy_as } => {
                let pending = db.upload(user, upload)?;
                if pending.receipt.is_some() {
                    return Ok(None);
                }
                if pending.offset != pending.size {
                    return Err(Fault::Conflict);
                }
                if let Some(old) = pending.replace.filter(|_| copy_as.is_none()) {
                    copies.protect(db, old)?;
                } else {
                    db.destination(pending.parent, copy_as.as_ref().unwrap_or(&pending.name))?;
                }
                if full && pending.size >= LARGE {
                    let file = paths::staged(&db.dirs.work, upload, false)?;
                    let stamp = Stamp::require(&file)?;
                    if pending.size != stamp.size {
                        return Err(Fault::Conflict);
                    }
                    let object = copies.add(db, &file, &stamp, true)?;
                    copies.ready.incoming = Some((stamp, object));
                }
            }
            Action::Restore {
                target,
                version,
                parent,
                name,
            } => {
                let item = db.matching(*target)?;
                let e = &item.entry;
                if e.kind != Kind::File {
                    return Ok(None);
                }
                if e.deleted.is_none() {
                    if version.is_none() || parent.is_some() || name.is_some() {
                        return Ok(None);
                    }
                    copies.protect(db, *target)?;
                } else {
                    db.destination(parent.unwrap_or(e.parent), name.as_ref().unwrap_or(&e.name))?;
                }
                if item.trash.is_none() || version.is_some() {
                    let (source, size) = db.retained(e.node, version.unwrap_or(e.version))?;
                    if size >= LARGE {
                        let stamp = Stamp::require(&source)?;
                        let work = copies.add(db, &source, &stamp, false)?;
                        copies.ready.restored = Some((work, stamp.clone()));
                        if full {
                            let object = copies.add(db, &source, &stamp, true)?;
                            copies.ready.incoming = Some((stamp, object));
                            if let Some(job) = copies.jobs.last_mut() {
                                job.optional = true;
                            }
                        }
                    }
                }
            }
            _ => return Ok(None),
        }
        if copies.jobs.is_empty() {
            return Ok(None);
        }
        match copies.reserve(db) {
            // The scanner saves the restored version once there is room.
            Err(Fault::Full) if copies.jobs.iter().any(|j| j.optional) => {
                copies.jobs.retain(|j| !j.optional);
                copies.ready.incoming = None;
                copies.reserve(db)?;
            }
            result => result?,
        }
        Ok(Some(copies))
    }

    pub(super) fn run(&mut self) -> Result<()> {
        for job in &self.jobs {
            match paths::snapshot(&job.to, &job.key, &job.from, &job.stamp) {
                Err(e) if job.optional && e.full() => self.ready.incoming = None,
                result => result?,
            }
        }
        Ok(())
    }

    /// Reopening the mount discards every temporary reservation. Do not
    /// adopt an orphan which the new connection could already have cleaned.
    pub(super) fn release(self, db: &Catalog) -> Result<Ready> {
        db.atomic(|| {
            for job in self.jobs {
                if db
                    .db
                    .execute("DELETE FROM transferring WHERE key=?", [job.key])?
                    != 1
                {
                    return Err(Fault::Conflict);
                }
            }
            Ok(())
        })?;
        Ok(self.ready)
    }
}

/// Keep exactly one finalizer or prefix reader per upload handle, one copy
/// per idempotency key and one restore per item. A disconnected HTTP request
/// may still be publishing. Its retry must see the committed receipt instead
/// of opening the stage or copying a retained version a second time.
#[derive(Default)]
pub(super) struct Gates<T> {
    gates: Mutex<std::collections::HashMap<String, std::sync::Weak<T>>>,
}
impl<T: Default> Gates<T> {
    pub(super) async fn get(&self, upload: &str) -> Arc<T> {
        let mut gates = self.gates.lock().await;
        gates.retain(|_, entry| entry.strong_count() > 0);
        if let Some(existing) = gates.get(upload).and_then(std::sync::Weak::upgrade) {
            existing
        } else {
            let gate = Arc::new(T::default());
            gates.insert(upload.to_owned(), Arc::downgrade(&gate));
            gate
        }
    }
}
impl Gates<Mutex<()>> {
    pub(super) async fn acquire(&self, upload: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.get(upload).await.lock_owned().await
    }
}

struct Pending {
    // Unlike the HTTP permit, this limit survives a disconnected client.
    _permit: tokio::sync::OwnedSemaphorePermit,
    copies: Copies,
    user: Principal,
    request: Action,
    ticket: Option<Ticket>,
}

enum Step {
    Done(Reply),
    // A folder holds large files whose bytes must be compared first.
    Verify(u64),
    Pending(Box<Pending>),
}

/// One turn with the library lock for a delete, finish or restore.
fn step(
    db: &Catalog,
    user: Principal,
    request: Action,
    ticket: Option<Ticket>,
    permits: Arc<tokio::sync::Semaphore>,
) -> Result<Step> {
    if let Some(t) = ticket.as_ref()
        && let Some(reply) = t.replay(db)?
    {
        return Ok(Step::Done(reply));
    }
    let folder = match &request {
        Action::Delete { target } => Some(target.node),
        _ => None,
    };
    let Some(copies) = Copies::plan(db, &user, &request)? else {
        return match (db.keyed(&user, request, ticket), folder) {
            (Err(Fault::Unverified), Some(node)) => Ok(Step::Verify(node)),
            (result, _) => result.map(Step::Done),
        };
    };
    let Ok(permit) = permits.try_acquire_owned() else {
        copies.release(db)?;
        return Err(Fault::Busy);
    };
    Ok(Step::Pending(Box::new(Pending {
        _permit: permit,
        copies,
        user,
        request,
        ticket,
    })))
}

impl Mount {
    /// Wait for the same upload or request to finish, and then for any other
    /// restore of the same item. A second restore, from another tab or with a
    /// new key, must see the new revision instead of copying once more. The
    /// item always comes last, so two requests cannot wait for each other.
    /// Upload handles are hex, so the other names cannot match one of them.
    pub(super) async fn queue(
        &self,
        request: &Action,
        ticket: Option<&Ticket>,
    ) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        let same = match (request, ticket) {
            (Action::Finish { upload, .. }, _) => Some(upload.clone()),
            (_, Some(ticket)) => Some(ticket.scope()),
            _ => None,
        };
        let item = match request {
            Action::Restore { target, .. } => Some(format!("restore:{}", target.node)),
            _ => None,
        };
        let mut held = Vec::new();
        for name in [same, item].into_iter().flatten() {
            held.push(self.finishes.acquire(&name).await);
        }
        held
    }

    pub(super) async fn dispatch(
        &self,
        state: &AppState,
        session: &SessionCtx,
        user: Principal,
        request: Action,
        ticket: Option<Ticket>,
    ) -> ApiResult<Reply> {
        if matches!(request, Action::ReviewMigration) {
            let reply = self
                .reviews
                .poll(&self.catalog, super::migration::WAIT)
                .await?;
            // The walk can outlast the session which asked for it.
            crate::auth::session::lookup_session(state, session.token_hash).await?;
            return Ok(reply);
        }
        if let Action::List {
            parent,
            trash: false,
            after: 0,
        } = request
        {
            return self.fresh_page(state, session, parent).await;
        }
        if !matches!(
            request,
            Action::Delete { .. } | Action::Finish { .. } | Action::Restore { .. }
        ) {
            return self
                .run(state, session, move |db| db.keyed(&user, request, ticket))
                .await;
        }
        // The task owns the entire reservation lifetime. Even if an HTTP
        // client disconnects mid-copy it releases all temporary pins.
        let started = std::time::Instant::now();
        let gate = self.queue(&request, ticket.as_ref()).await;
        if started.elapsed() >= std::time::Duration::from_millis(100) {
            crate::auth::session::lookup_session(state, session.token_hash).await?;
        }
        let tasks = state;
        let state = state.clone();
        let session = session.clone();
        let mount = self.clone();
        let permits = self.copies.clone();
        let work = async move {
            let _gate = gate;
            // Another application may keep changing the folder.
            for attempts in (0..3).rev() {
                let (request, ticket, permits) = (request.clone(), ticket.clone(), permits.clone());
                let step = mount
                    .run(&state, &session, move |db| {
                        step(db, user, request, ticket, permits)
                    })
                    .await?;
                match step {
                    Step::Done(reply) => return Ok(reply),
                    Step::Pending(pending) => {
                        return pending.complete(&state, &session, mount.catalog).await;
                    }
                    Step::Verify(_) if attempts == 0 => break,
                    Step::Verify(node) => {
                        let _one = mount.verifier.lock().await;
                        super::checks::verify_tree(&mount.catalog, node).await?;
                        crate::auth::session::lookup_session(&state, session.token_hash).await?;
                    }
                }
            }
            Err(Fault::Busy.into())
        };
        tasks.detach(work).await.map_err(ApiError::internal)?
    }
}

impl Pending {
    async fn complete(
        mut self,
        state: &AppState,
        session: &SessionCtx,
        catalog: Arc<Mutex<Slot>>,
    ) -> ApiResult<Reply> {
        let (pending, result) = tokio::task::spawn_blocking(move || {
            let result = self.copies.run();
            (self, result)
        })
        .await
        .map_err(ApiError::internal)?;
        let mut slot = catalog.lock_owned().await;
        let active = crate::auth::session::lookup_session(state, session.token_hash).await;
        tokio::task::spawn_blocking(move || {
            let db = match slot.get() {
                Ok(db) => db,
                Err(error) => {
                    if let Some(db) = slot.current.as_ref() {
                        let _ = pending.copies.release(db);
                    }
                    return Err(error.into());
                }
            };
            let ready = pending.copies.release(db)?;
            active?;
            result?;
            db.keyed_ready(&pending.user, pending.request, pending.ticket, ready)
                .map_err(Into::into)
        })
        .await
        .map_err(ApiError::internal)?
    }
}
