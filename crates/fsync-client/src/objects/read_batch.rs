//! Coalesce simultaneous small reads within one client, space and origin.
//! Only the network transfer is shared. Every reader still verifies its
//! container against its own reference before caching or returning data.

use crate::{api::Api, error::Error, host::HostError};
use fsync_proto::{
    ErrorCode,
    api::{ChunkRead, READ_BATCH, READ_BATCH_BYTES, ReadBatch, WholeChunk},
    codec::from_seq,
    ids::SpaceId,
};
use futures::{
    FutureExt,
    future::{Either, LocalBoxFuture, Shared, select, select_all},
    lock::{Mutex, MutexGuard},
};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

#[derive(Default)]
pub(crate) struct Reads {
    pub(super) first: Mutex<()>,
    // Bound individual retries across every window in this client. A
    // storage outage must not multiply one failed read into a burst.
    fallback: [Mutex<()>; 4],
    // Dropping the last caller also drops the timer or the HTTP request.
    collecting: RefCell<Weak<Window>>,
}

struct Ticket {
    request: WholeChunk,
    result: RefCell<Option<Vec<u8>>>,
}

type Waiting = Rc<RefCell<Option<Vec<Weak<Ticket>>>>>;

/// Only an actual failed group should enter the retry queue. An empty
/// coalescing window is an ordinary first attempt.
#[derive(Debug)]
pub(super) enum Transfer {
    Ready(Vec<u8>),
    Direct,
    Retry(Rc<Cell<bool>>),
}

struct Window {
    offline: Rc<Cell<bool>>,
    space: SpaceId,
    base: Option<String>,
    waiting: Waiting,
    ready: Shared<LocalBoxFuture<'static, Result<(), Error>>>,
}

impl Reads {
    pub(super) async fn get(
        &self,
        api: &Api,
        space: SpaceId,
        base: Option<String>,
        request: WholeChunk,
        limit: u16,
    ) -> Result<Transfer, Error> {
        let ticket = Rc::new(Ticket {
            request,
            result: RefCell::default(),
        });
        let limit = usize::from(limit.min(READ_BATCH));
        let current = self.collecting.borrow().upgrade();
        let window = if let Some(w) = current
            && w.space == space
            && w.base == base
            && w.join(&ticket, limit)
        {
            w
        } else {
            let waiting = Rc::new(RefCell::new(Some(vec![Rc::downgrade(&ticket)])));
            let ready = send(api.clone(), space, base.clone(), waiting.clone())
                .boxed_local()
                .shared();
            let w = Rc::new(Window {
                offline: Rc::default(),
                space,
                base,
                waiting,
                ready,
            });
            self.collecting.replace(Rc::downgrade(&w));
            w
        };
        match window.wait(api).await {
            Ok(()) => Ok(ticket
                .result
                .take()
                .map_or(Transfer::Direct, Transfer::Ready)),
            // A missing member, a broken body or a failed pool must not
            // take other files with it. Discard all grouped frames on
            // framing errors. Each retry gets a fresh authorization check.
            Err(e)
                if e.outcome_unknown()
                    || matches!(e, Error::Protocol(_))
                    || matches!(
                        e.code(),
                        Some(ErrorCode::NotFound | ErrorCode::BatchTooLarge)
                    ) =>
            {
                Ok(Transfer::Retry(window.offline.clone()))
            }
            Err(e) => Err(e),
        }
    }

    /// Stop queuing more timeout-length attempts for a stalled group.
    /// A quick disconnect can be specific to one file. In that case keep
    /// trying its siblings, even when the host also reports it as Offline.
    pub(super) async fn retry<T>(
        &self,
        api: &Api,
        offline: Rc<Cell<bool>>,
        individual: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        if offline.get() {
            return Err(Error::Offline);
        }
        let _slot = self.single(api).await?;
        if offline.get() {
            return Err(Error::Offline);
        }
        let started = api.host.now_ms();
        let result = individual.await;
        if matches!(result, Err(Error::Offline))
            && api.host.now_ms().saturating_sub(started) >= crate::config::HTTP_TIMEOUT_MS / 2
        {
            offline.set(true);
        }
        result
    }

    async fn single(&self, api: &Api) -> Result<MutexGuard<'_, ()>, Error> {
        let available = select_all(self.fallback.iter().map(Mutex::lock));
        if let Some(cancel) = api.host.read_cancel() {
            match select(cancel, available).await {
                Either::Left(_) => Err(HostError::Cancelled.into()),
                Either::Right(((permit, _, _), _)) => Ok(permit),
            }
        } else {
            Ok(available.await.0)
        }
    }
}

impl Window {
    fn join(&self, ticket: &Rc<Ticket>, limit: usize) -> bool {
        let mut waiting = self.waiting.borrow_mut();
        let Some(group) = waiting.as_mut() else {
            return false;
        };
        if group.len() >= limit {
            return false;
        }
        group.push(Rc::downgrade(ticket));
        true
    }

    async fn wait(&self, api: &Api) -> Result<(), Error> {
        let ready = self.ready.clone();
        if let Some(cancel) = api.host.read_cancel() {
            match select(cancel, ready).await {
                Either::Left(_) => Err(HostError::Cancelled.into()),
                Either::Right((result, _)) => result,
            }
        } else {
            ready.await
        }
    }
}

async fn send(
    api: Api,
    space: SpaceId,
    base: Option<String>,
    waiting: Waiting,
) -> Result<(), Error> {
    // Give concurrent local cache probes one short turn to finish.
    api.host.clock.sleep_ms(2).await;
    let tickets: Vec<_> = waiting
        .take()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|weak| weak.upgrade())
        .collect();
    if tickets.len() < 2 {
        return Ok(());
    }
    let batch = ReadBatch {
        reads: tickets.iter().map(|t| t.request).collect(),
    };
    let body = api.chunks_read_batch(&space, &batch, base).await?;
    distribute(&tickets, &body)
}

fn distribute(tickets: &[Rc<Ticket>], body: &[u8]) -> Result<(), Error> {
    let invalid = || Error::Protocol("invalid grouped chunk read".into());
    let mut remaining = READ_BATCH_BYTES;
    // Each framing prefix is an array, a fixed-size ID and a length.
    if body.len() as u64 > remaining + 64 * tickets.len() as u64 {
        return Err(invalid());
    }
    let mut seq = from_seq::<ChunkRead>(body);
    for ticket in tickets {
        let frame = seq.next().ok_or_else(invalid)?.map_err(|_| invalid())?;
        if frame.chunk_id != ticket.request.chunk_id {
            return Err(invalid());
        }
        remaining = remaining
            .checked_sub(frame.ciphertext.0.len() as u64)
            .ok_or_else(invalid)?;
        ticket.result.replace(Some(frame.ciphertext.0));
    }
    if seq.next().is_some() {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
