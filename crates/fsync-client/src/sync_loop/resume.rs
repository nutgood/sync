//! Reconnect pulls and long polls share the session's receive loop. A
//! deferred space has no poll or subscription until its pull finishes.

use super::*;
use futures::channel::{mpsc, oneshot};

type Request = (Rc<SpaceCell>, oneshot::Sender<Result<(), Error>>);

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
    };
    pulls.refresh().await?;
    // Either side can finish first. The session can release its senders
    // before finishing a flush. Conversely a worker may still be publishing
    // a committed record when the session and its senders are dropped.
    let (result, ()) = futures::join!(session(pulls), worker);
    result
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
}

pub(super) async fn list(inner: &Inner) -> Result<Vec<SpaceSummary>, Error> {
    crate::resume_creates(inner, None).await?;
    list_for_sync(inner, true).await
}

fn retry_space(e: &Error) -> bool {
    matches!(
        e,
        Error::Server {
            code: ErrorCode::Internal | ErrorCode::Unavailable,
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
        let delay = backoff.next_delay().max(hinted.saturating_mul(1000));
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
    pub(super) async fn refresh(&mut self) -> Result<(), Error> {
        let inner = self.inner;
        let listed = list(inner)
            .await?
            .into_iter()
            .map(|summary| (summary.space_id, summary))
            .collect::<BTreeMap<_, _>>();
        for cell in followed(inner) {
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

    pub(super) fn poll(&mut self, cell: Rc<SpaceCell>, delay_ms: u64) {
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
