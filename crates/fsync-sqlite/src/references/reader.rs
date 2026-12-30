//! Persist the verified page, next cursor and application rows as one unit.
//! Losing access suspends the projection without discarding rejected drafts.
use super::*;
use fsync_client::references::Applied;
use fsync_proto::ErrorCode;

impl Binding {
    fn consumer(&self, lib: &Library) -> Result<Subscription> {
        self.check(lib)?;
        if self.publisher {
            return Err(Error::Policy("Use publisher refresh for an owner binding"));
        }
        let expected = self
            .engine
            .conn
            .prepare("SELECT space FROM __fsync_ref_expected")?
            .query_map([], |r| Ok(SpaceId(r.get(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Subscription::new(lib.scope(), None, expected))
    }

    /// Suspend results immediately on local access invalidation. The next
    /// follow requests a replacement snapshot and keeps the old cut as a floor.
    pub fn invalidate(&mut self) -> Result<()> {
        if self.publisher {
            return Err(Error::Policy("Only a reader follows a filtered view"));
        }
        self.validated = false;
        self.subscription = None;
        self.suspend_store()
    }

    // Both callbacks passed to poll_guarded use this connection. No SQL
    // transaction remains open across a network or verification await.
    fn suspend_store(&self) -> Result<()> {
        let count = self.engine.conn.execute(
            "UPDATE __fsync_ref_state SET ready=0,verified=0,reset=1,ack=1 WHERE session=?1",
            [self.session.as_ref()],
        )?;
        if count != 1 {
            return Err(Error::Stale);
        }
        Ok(())
    }

    /// Recover the SDK's verified state from pages committed with the SQL view.
    /// Uses cached memberships and signer chains when available. A changed
    /// membership requires a fresh snapshot before the view can be queried.
    pub async fn replay(&mut self, lib: &Library) -> Result<Progress> {
        let mut sub = self.consumer(lib)?;
        self.validated = false;
        self.subscription = None;
        let (pages, cut, reset, start, base, prior) = self.engine.conn.query_row(
            "SELECT pages,position,reset,page_start,page_base,prior_cut FROM __fsync_ref_state",
            [],
            |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, u64>(3)?,
                    r.get::<_, u64>(4)?,
                    r.get::<_, Option<u64>>(5)?,
                ))
            },
        )?;
        if !reset {
            if start > base || (start < base && prior.is_none()) {
                self.invalidate()?;
                return Err(Error::InvalidChange);
            }
            for seq in start..base.checked_add(pages).ok_or(Error::InvalidChange)? {
                let raw = self
                    .engine
                    .conn
                    .query_row(
                        "SELECT page FROM __fsync_ref_pages WHERE seq=?1",
                        [seq],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .optional()?;
                let Some(raw) = raw else {
                    self.invalidate()?;
                    return Err(Error::MissingDependency);
                };
                let part = seq - if seq < base { start } else { base };
                if let Err(error) = sub.replay(lib, part, &raw).await {
                    if Subscription::invalidates_view(&error) {
                        self.invalidate()?;
                    }
                    return Err(error.into());
                }
            }
            // Earlier journals kept the prefix but hid SQL while staging
            // ordinary deltas. Leave them hidden until the next commit.
            if sub.progress().cut != cut
                || (prior.is_some() && sub.retained().map(|p| p.cut) != prior)
            {
                self.invalidate()?;
                return Err(Error::InvalidChange);
            }
        }
        self.check(lib)?;
        let progress = sub.progress();
        self.validated = !reset;
        self.subscription = Some(sub);
        Ok(progress)
    }

    fn commit_page(&self, lib: &Library, part: Applied<'_>) -> Result<()> {
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        let (pages, cut, mut start, mut base, was_verified) = db.query_row(
            "SELECT pages,position,page_start,page_base,verified FROM __fsync_ref_state",
            [],
            |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, u64>(2)?,
                    r.get::<_, u64>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )?;
        if part.progress.cut < cut || part.sequence != if part.replace { 0 } else { pages } {
            return Err(Error::Stale);
        }
        // During routine compaction the previous generation is immutable
        // and readable. Discard it only alongside the complete replacement.
        if part.replace && part.retained.is_some() {
            base = base.checked_add(pages).ok_or(Error::InvalidChange)?;
        } else if part.replace {
            db.execute("DELETE FROM __fsync_ref_pages", [])?;
            start = 0;
            base = 0;
        } else if part.retained.is_none() && start < base {
            db.execute("DELETE FROM __fsync_ref_pages WHERE seq<?1", [base])?;
            start = base;
        }
        db.execute(
            "INSERT INTO __fsync_ref_pages VALUES(?1,?2)",
            params![
                base.checked_add(part.sequence)
                    .ok_or(Error::InvalidChange)?,
                part.page
            ],
        )?;
        let ready = if let Some(catalog) = part.catalog {
            // Preparing an endpoint can also hide its dependent joins.
            // Rebuild dependencies in either direction at that boundary.
            if let Some(rows) = part.changed_rows(self.policy)
                && rows.clone().all(|row| row.available())
                && !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM __fsync_ref_preparing)
                     OR EXISTS(SELECT 1 FROM __fsync_ref_private)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?
            {
                let mode = if part.added_links {
                    projection::Projection::AddLinks
                } else {
                    projection::Projection::Edit
                };
                self.apply_rows(lib, rows.map(Ok), mode)?
            } else {
                self.project(lib, catalog.rows(self.policy).map(Ok))?
            }
        } else {
            part.retained.is_some()
        };
        // A local receipt may already have moved the visible caption
        // ahead of the retained checkpoint. No incomplete page can
        // certify those SQL rows again.
        let verified = if part.progress.complete {
            part.progress.verified
        } else {
            was_verified && part.retained.is_some_and(|p| p.verified)
        };
        db.execute(
            "UPDATE __fsync_ref_state SET pages=?1, position=?2, ready=?3, verified=?4,
            reset=0, ack=0,page_start=?5,page_base=?6,prior_cut=?7",
            params![
                part.sequence + 1,
                part.progress.cut,
                ready,
                ready && verified,
                start,
                base,
                part.retained.map(|p| p.cut)
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Consume one network page. Repeat until complete. Check [Self::status]
    /// for SQL visibility, since a complete feed can still await access keys.
    pub async fn follow(&mut self, lib: &Library, budget: u32) -> Result<Progress> {
        self.check(lib)?;
        if self.subscription.is_none() {
            match self.replay(lib).await {
                Ok(_) => (),
                Err(Error::Sync(e)) if Subscription::invalidates_view(&e) => {
                    self.subscription = Some(self.consumer(lib)?);
                }
                Err(Error::MissingDependency | Error::InvalidChange) => {
                    self.subscription = Some(self.consumer(lib)?);
                }
                Err(err) => return Err(err),
            }
        }
        let mut sub = self.subscription.take().ok_or(Error::InvalidChange)?;
        // If this future is dropped in the middle of a page, force a
        // revalidation of the last committed view before any further reads.
        let was_validated = std::mem::take(&mut self.validated);
        // ack=0 means the receipt might need repeating. A negotiated
        // FOLLOW carries the persisted cursor even on the first poll
        // after a crash, so it also covers an interrupted ACK.
        if !sub.acknowledges_on_follow(lib)?
            && !self
                .engine
                .conn
                .query_row("SELECT ack FROM __fsync_ref_state", [], |r| {
                    r.get::<_, bool>(0)
                })?
        {
            match sub.acknowledge(lib).await {
                Ok(()) => (),
                Err(e) if e.code() == Some(&ErrorCode::CursorExpired) => {
                    self.invalidate()?;
                    sub.invalidate();
                }
                Err(e) => {
                    if Subscription::invalidates_view(&e) {
                        self.invalidate()?;
                    } else {
                        self.validated = was_validated;
                        self.subscription = Some(sub);
                    }
                    return Err(e.into());
                }
            }
        }
        let mut committing = false;
        let mut committed = false;
        let result = sub
            .poll_guarded(
                lib,
                budget,
                || self.suspend_store(),
                |page| {
                    committing = true;
                    self.commit_page(lib, page)?;
                    committed = true;
                    Ok::<_, Error>(())
                },
            )
            .await;
        if result.is_ok() {
            // Avoid a second disk commit just to remember a successful
            // receipt. Still reject a binding replaced during the await.
            if !sub.acknowledges_on_follow(lib)? {
                self.engine.conn.execute(
                    "UPDATE __fsync_ref_state SET ack=1 WHERE session=?1 AND ack=0",
                    [self.session.as_ref()],
                )?;
            }
            self.live()?;
            self.validated = true;
        } else if let Err(error) = &result {
            if matches!(error,Error::Sync(e) if Subscription::invalidates_view(e))
                || matches!(error, Error::MissingDependency | Error::InvalidChange)
            {
                self.invalidate()?;
                return result;
            }
            if !committing && sub.must_suspend() {
                // Access was invalidated but even the first page of the
                // replacement could not be fetched. Block an offline replay.
                self.invalidate()?;
                return result;
            }
            if !committing && sub.needs_snapshot() {
                // A chain fetch during verification failed without any
                // access invalidation. Keep the complete local cut and
                // reconstruct the consumer from it on the next attempt.
                self.validated = was_validated;
                return result;
            }
            if committing && !committed || sub.needs_snapshot() {
                // An interrupted application transaction, including SQLITE_BUSY,
                // leaves its prior page, cursor and acknowledged position intact.
                // Rebuild the in-memory consumer from that durable prefix.
                return result;
            }
            self.validated = committed || was_validated;
        }
        self.subscription = Some(sub);
        if result.as_ref().is_ok_and(|p| p.idle && p.verified) {
            self.recertify(lib)?;
        }
        result
    }

    // Editing or discarding a draft clears the coverage mark, because SQL may
    // then differ from the signed view. An idle feed sends no page to restore
    // it. With no drafts left, project the same verified cut once more.
    fn recertify(&self, lib: &Library) -> Result<()> {
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        let due: bool = db.query_row(
            "SELECT verified=0 AND NOT EXISTS(SELECT 1 FROM __fsync_ref_queue)
                FROM __fsync_ref_state",
            [],
            |r| r.get(0),
        )?;
        let catalog = self.subscription.as_ref().and_then(Subscription::catalog);
        if let Some(catalog) = catalog.filter(|_| due) {
            let ready = self.project(lib, catalog.rows(self.policy).map(Ok))?;
            db.execute("UPDATE __fsync_ref_state SET ready=?1,verified=?1", [ready])?;
        }
        tx.commit()?;
        Ok(())
    }
}
