//! Reconnect pulls and long polls share the session's receive loop. A
//! deferred space has no poll or subscription until its pull finishes.

use super::*;
use futures::channel::{mpsc, oneshot};

type Request = (Rc<SpaceCell>, oneshot::Sender<Result<(), Error>>);

// C-18.11. A socket can outlive several sessions and a notice can be lost
// without a disconnect. Check again during an existing space-list refresh.
const RESET_RECHECK_MS: u64 = 3_600_000;

// A catch-up can hold the space mutex while waiting for HTTP. Drive these
// requests alongside the entire session, including any handler waiting for
// that mutex. Sleeping retries consume no request slots. When a session
// ends we discard queued retries but let active pulls publish their state.
// An IndexedDB commit may complete even after its future is dropped.
pub(super) async fn run<'a, T, F>(
    inner: &'a Inner,
    session: impl FnOnce(Pulls<'a>) -> F,
) -> Result<T, Error>
where
    F: Future<Output = Result<T, Error>>,
{
    let (send, receive) = mpsc::unbounded::<Request>();
    let worker = receive.for_each_concurrent(8, |(cell, reply)| async move {
        if reply.is_canceled() {
            return;
        }
        let result = if cell.rec.borrow().followed && !cell.is_faulted() {
            catch_up(inner, &cell).await
        } else {
            Ok(())
        };
        let _ = reply.send(result);
    });
    let mut pulls = Pulls {
        inner,
        send,
        pending: FuturesUnordered::new(),
        deferred: BTreeSet::new(),
        polling: BTreeSet::new(),
        backoffs: BTreeMap::new(),
        redirected: BTreeSet::new(),
        reset_checked_at: None,
    };
    pulls.refresh().await?;
    // Either side can finish first. The session can release its senders
    // before finishing a flush. Conversely a worker may still be publishing
    // a committed record when the session and its senders are dropped.
    match select(Box::pin(session(pulls)), inner.db.background(worker)).await {
        Either::Left((result, active)) => {
            active.finish_writes().await;
            result
        }
        Either::Right(((), session)) => session.await,
    }
}

enum Done {
    Log(SpaceId, Result<Vec<u8>, Error>),
    Pull(SpaceId, Result<(), Error>),
}

pub(super) struct Pulls<'a> {
    inner: &'a Inner,
    send: mpsc::UnboundedSender<Request>,
    pending: FuturesUnordered<LocalBoxFuture<'a, Done>>,
    deferred: BTreeSet<SpaceId>,
    polling: BTreeSet<SpaceId>,
    backoffs: BTreeMap<SpaceId, Backoff>,
    redirected: BTreeSet<SpaceId>,
    reset_checked_at: Option<u64>,
}

pub(super) async fn list(inner: &Inner) -> Result<Vec<SpaceSummary>, Error> {
    crate::resume_creates(inner, None).await?;
    // Even a fresh socket can open while HTTP is down. Both transports
    // must reach the space list before declaring the client online.
    let spaces = list_for_sync(inner, true).await?;
    inner.set_online(true);
    Ok(spaces)
}

fn retry_space(e: &Error) -> bool {
    e.is_document_stop()
        || matches!(
            e,
            Error::Server {
                code: ErrorCode::Internal | ErrorCode::Unavailable | ErrorCode::RateLimited,
                ..
            }
        )
}

async fn retry(
    inner: &Inner,
    send: mpsc::UnboundedSender<Request>,
    cell: &Rc<SpaceCell>,
    mut error: Error,
) -> Result<(), Error> {
    let mut backoff = Backoff::new();
    loop {
        let hinted = error.problem().and_then(|p| p.retry_after).unwrap_or(0);
        let delay = if error.is_document_stop() {
            super::DOCUMENT_RETRY_MS
        } else {
            backoff.next_delay().max(hinted.saturating_mul(1000))
        };
        inner.host.clock.sleep_ms(delay).await;
        if !cell.rec.borrow().followed || cell.is_faulted() {
            return Ok(());
        }
        let (reply, done) = oneshot::channel();
        send.unbounded_send((cell.clone(), reply))
            .map_err(|_| Error::Offline)?;
        match done.await.map_err(|_| Error::Offline)? {
            Err(e) if retry_space(&e) => error = e,
            Err(e) if matches!(e, Error::Store(_)) || crate::membership::transient(&e) => {
                return Err(e);
            }
            _ => return Ok(()),
        }
    }
}

impl<'a> Pulls<'a> {
    pub(super) async fn notify(&mut self, kind: &str, reference: &str) {
        let result = super::handle_notify(self.inner, kind, reference).await;
        if kind == "reset_started" {
            // Keep this connection alive on failure, but retry the account
            // read at the next refresh even if we have no remembered date.
            self.reset_checked_at = result.ok().map(|_| self.inner.now_ms());
        }
    }

    pub(super) async fn on_wake(&mut self, wake: Wake) -> Result<(), Error> {
        match wake {
            // Unlocking changes the keys this device can use. It need not
            // change any space's log or cause another push to arrive.
            Wake::Unlocked => self.refresh().await,
            Wake::Refresh => list(self.inner).await.map(|_| ()),
            _ => Ok(()),
        }
    }

    pub(super) async fn refresh(&mut self) -> Result<(), Error> {
        let inner = self.inner;
        // C-18.11: a disconnected device may have missed either the
        // start or cancellation of a reset. Long polls have no notices.
        // After a failed check, keep syncing and retry on the next refresh.
        let check_reset = {
            let age = self
                .reset_checked_at
                .and_then(|at| inner.now_ms().checked_sub(at));
            let status = inner.status.borrow();
            !status.realtime
                || status.reset_at_ms.is_some()
                || age.is_none_or(|ms| ms >= RESET_RECHECK_MS)
        };
        if check_reset {
            self.reset_checked_at = crate::account::onboard::me(inner)
                .await
                .ok()
                .map(|_| inner.now_ms());
        }
        let listed = list(inner)
            .await?
            .into_iter()
            .map(|summary| (summary.space_id, summary))
            .collect::<BTreeMap<_, _>>();
        for cell in pull_order(inner) {
            if self.deferred.contains(&cell.id) {
                continue;
            }
            let result = catch_up_listed(inner, &cell, listed.get(&cell.id)).await;
            self.settle(&cell, result.map(|_| ()))?;
        }
        Ok(())
    }

    /// A push can require HTTP too, for instance to verify a new device.
    /// Retry a failed space without waiting for another message from it.
    pub(super) fn settle(
        &mut self,
        cell: &Rc<SpaceCell>,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        match result {
            Err(e) if retry_space(&e) => {
                if self.deferred.insert(cell.id) {
                    let send = self.send.clone();
                    let cell = cell.clone();
                    let inner = self.inner;
                    self.pending.push(Box::pin(async move {
                        Done::Pull(cell.id, retry(inner, send, &cell, e).await)
                    }));
                }
            }
            Err(e) if matches!(e, Error::Store(_)) || crate::membership::transient(&e) => {
                return Err(e);
            }
            _ => {}
        }
        Ok(())
    }

    // A client without a socket passes zero remaining slots. Keep a poll
    // for every ready space that does not fit on the current connection.
    pub(super) fn follow(
        &mut self,
        subscribed: &BTreeSet<SpaceId>,
        slots: usize,
    ) -> Vec<Rc<SpaceCell>> {
        let mut ready = followed(self.inner);
        ready.sort_by_key(|c| c.id);
        let mut new = Vec::new();
        for cell in ready {
            if self.deferred.contains(&cell.id)
                || self.polling.contains(&cell.id)
                || subscribed.contains(&cell.id)
            {
                continue;
            }
            if new.len() < slots {
                new.push(cell);
            } else {
                self.poll(cell, 0);
            }
        }
        new
    }

    /// A healthy space must not reset the backoff of a blocked one.
    pub(super) async fn repoll(
        &mut self,
        id: SpaceId,
        result: Result<Vec<u8>, Error>,
    ) -> Result<(), Error> {
        let mut backoff = self.backoffs.remove(&id).unwrap_or_default();
        if let Some(cell) = self.inner.space_cell(&id)
            && let Some(delay) = after_poll(
                self.inner,
                &cell,
                result,
                &mut backoff,
                &mut self.redirected,
            )
            .await?
        {
            if delay > 0 {
                self.backoffs.insert(id, backoff);
            }
            self.poll(cell, delay);
        } else {
            self.redirected.remove(&id);
        }
        Ok(())
    }

    fn poll(&mut self, cell: Rc<SpaceCell>, delay_ms: u64) {
        if self.deferred.contains(&cell.id) || !self.polling.insert(cell.id) {
            return;
        }
        let inner = self.inner;
        self.pending.push(Box::pin(async move {
            if delay_ms > 0 {
                inner.host.clock.sleep_ms(delay_ms).await;
            }
            let seq = cell.rec.borrow().seq;
            let r = inner
                .api
                .log_get(
                    &cell.id,
                    seq,
                    LOG_PAGE_LIMIT,
                    Some(LONG_POLL_WAIT_S),
                    cell.base(),
                )
                .await;
            Done::Log(cell.id, r)
        }));
    }

    pub(super) async fn next(&mut self) -> Tick {
        match self.pending.next().await {
            None => futures::future::pending().await,
            Some(Done::Log(id, result)) => {
                self.polling.remove(&id);
                Tick::Poll(id, result)
            }
            Some(Done::Pull(id, result)) => {
                self.deferred.remove(&id);
                match result {
                    Ok(()) => Tick::Wake(Some(Wake::Followed)),
                    Err(e) => Tick::Failed(e),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Event;
    use crate::store::memory::MemoryStore;
    use crate::testing::flows::{open, problem_resp, report_reset, server, signed_up};

    #[test]
    fn failed_reset_notifications_retry_on_the_same_connection() {
        let srv = server();
        let sync = open(&srv, &MemoryStore::new(), "travel@example.org", "laptop");
        signed_up(&sync);
        let inner = &*sync.inner;
        inner.update_status(|s| s.realtime = true);
        let sync = &sync;
        pollster::block_on(super::run(inner, |mut pulls| async move {
            let mut previous = None;
            for at in [Some(1_900_000_000_000), None] {
                report_reset(&srv, at);
                srv.set_intercept(|req| {
                    req.url
                        .ends_with("/v1/me")
                        .then(|| problem_resp(crate::ProtoErrorCode::Unavailable))
                });
                pulls.notify("reset_started", "").await;
                assert_eq!(sync.status().reset_at_ms, previous);
                srv.set_intercept(|_| None);
                // The five-minute refresh runs on the same live connection.
                pulls.refresh().await?;
                assert_eq!(sync.status().reset_at_ms, at);
                previous = at;
            }
            Ok(())
        }))
        .unwrap();
    }

    #[test]
    fn a_live_connection_recovers_a_missing_reset_notice() {
        let srv = server();
        let sync = open(&srv, &MemoryStore::new(), "travel@example.org", "laptop");
        signed_up(&sync);
        let inner = &*sync.inner;
        inner.update_status(|s| s.realtime = true);
        let (sync, srv) = (&sync, &srv);
        pollster::block_on(super::run(inner, |mut pulls| async move {
            // Another device starts a reset. The socket stays up but its
            // notification never arrives, so there is no failed read to retry.
            let at = 1_900_000_000_000;
            report_reset(srv, Some(at));
            let mut events = sync.events();
            let before = srv.state.borrow().log.len();
            let reads = || {
                srv.state.borrow().log[before..]
                    .iter()
                    .filter(|(_, path)| path.ends_with("/me"))
                    .count()
            };
            srv.clock.advance(3_600_000 - 1);
            pulls.refresh().await?;
            assert_eq!(reads(), 0);
            srv.clock.advance(1);
            pulls.refresh().await?;
            assert_eq!(reads(), 1);
            assert_eq!(sync.status().reset_at_ms, Some(at));
            assert!(std::iter::from_fn(|| events.try_next()).any(
                |e| matches!(e, Event::ResetStarted { effective_at_ms } if effective_at_ms == at)
            ));

            // While a date is known, catch a missed cancellation at the
            // next ordinary refresh. That confirmation starts a new hour.
            report_reset(srv, None);
            srv.clock.advance(super::SPACE_LIST_REFRESH_MS);
            pulls.refresh().await?;
            assert_eq!(reads(), 2);
            assert_eq!(sync.status().reset_at_ms, None);
            srv.clock.advance(super::SPACE_LIST_REFRESH_MS);
            pulls.refresh().await?;
            assert_eq!(reads(), 2);
            Ok(())
        }))
        .unwrap();
    }

    #[test]
    fn a_missed_reset_is_discovered_on_connect_and_when_polling() {
        let srv = server();
        let sync = open(&srv, &MemoryStore::new(), "travel@example.org", "laptop");
        signed_up(&sync);
        let (sync, srv) = (&sync, &srv);
        let inner = &*sync.inner;
        let at = Some(1_900_000_000_000);
        for live in [true, false] {
            inner.update_status(|s| s.realtime = live);
            // A reset began while this replica was closed. There is
            // no date in memory and no notification to wait for.
            report_reset(srv, at);
            pollster::block_on(super::run(inner, |mut pulls| async move {
                assert_eq!(sync.status().reset_at_ms, at);
                report_reset(srv, None);
                pulls.refresh().await?;
                assert_eq!(sync.status().reset_at_ms, None);
                let before = srv.state.borrow().log.len();
                report_reset(srv, at);
                pulls.refresh().await?;
                // Only polling needs an extra check on every refresh.
                assert_eq!(sync.status().reset_at_ms, if live { None } else { at });
                let reads = srv.state.borrow().log[before..]
                    .iter()
                    .filter(|(_, path)| path.ends_with("/me"))
                    .count();
                assert_eq!(reads, usize::from(!live));
                report_reset(srv, None);
                pulls.refresh().await
            }))
            .unwrap();
        }

        // Failed discovery leaves the connection usable and retries
        // at the next refresh even if realtime is now available.
        inner.update_status(|s| s.realtime = true);
        srv.set_intercept(|req| {
            req.url
                .ends_with("/v1/me")
                .then(|| problem_resp(crate::ProtoErrorCode::Unavailable))
        });
        pollster::block_on(super::run(inner, |mut pulls| async move {
            assert_eq!(sync.status().reset_at_ms, None);
            srv.set_intercept(|_| None);
            report_reset(srv, at);
            pulls.refresh().await?;
            assert_eq!(sync.status().reset_at_ms, at);
            Ok(())
        }))
        .unwrap();
    }
}
