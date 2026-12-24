//! Bounded, ordered transfers over a changing link. A retry must keep the
//! bytes of a non-seekable source until the server has confirmed them. It
//! must never write a successfully delivered range to the destination twice.

use super::pace::{MIN_PART, Pace, Window};
use super::{Error, Filesystem, Method, Range, Read, Reply, Req, Target, transient};
use crate::HttpResponse;
use crate::retry::Backoff;
use futures::{TryStreamExt, stream};
use std::cell::Cell;

#[derive(Clone, Copy)]
pub(super) enum Route<'a> {
    Read {
        target: Target,
        version: Option<u64>,
    },
    Write {
        upload: &'a str,
        path: &'a str,
        end: u64,
    },
}

impl Route<'_> {
    fn request(self, base: &str, range: &Range<u64>, bytes: Vec<u8>) -> Result<Req, Error> {
        let offset = range.start;
        Ok(match self {
            Self::Read { target, version } => Req::new(Method::Post, format!("{base}/read"))
                .json(&Read {
                    target,
                    version,
                    offset,
                    length: (range.end - offset) as u32,
                })?
                .cancellable_read(),
            Self::Write { path, .. } => {
                Req::new(Method::Put, format!("{base}/uploads/{path}/{offset}")).octets(bytes)
            }
        })
    }

    fn accept(self, span: &Range<u64>, response: HttpResponse) -> Result<Vec<u8>, Error> {
        match self {
            Self::Read { .. } => read_bytes(response, span.end - span.start),
            Self::Write { upload, end, .. } => {
                // Replayed parts can report a later position. Only advance
                // through the exact bytes we have checked, in source order.
                ack(response, upload, span.end, end)?;
                Ok(Vec::new())
            }
        }
    }

    fn rate<'a>(self, fs: &'a Filesystem<'_>) -> &'a Pace {
        let rates = &fs.api.file_rates;
        match self {
            Self::Read { .. } => &rates.download,
            Self::Write { .. } => &rates.upload,
        }
    }
}

pub(super) fn read_bytes(response: HttpResponse, length: u64) -> Result<Vec<u8>, Error> {
    if response.body.len() as u64 != length
        || response.header("content-type") != Some("application/octet-stream")
    {
        return Err(Error::Protocol("unexpected library range response".into()));
    }
    Ok(response.body)
}

pub(super) fn ack(
    response: HttpResponse,
    upload: &str,
    expected: u64,
    end: u64,
) -> Result<u64, Error> {
    match serde_json::from_slice(&response.body)
        .map_err(|e| Error::Protocol(format!("response: {e}")))?
    {
        Reply::Upload {
            upload: returned,
            offset: next,
        } if returned == upload && (expected..=end).contains(&next) => Ok(next),
        _ => Err(Error::Protocol("unexpected library upload response".into())),
    }
}

enum Part {
    Complete(Vec<u8>),
    // No copy of the input is kept once the request has succeeded.
    Recover(Box<Req>, Option<Error>),
}

fn cooldown(e: &Error) -> Option<u64> {
    e.problem()
        .and_then(|p| p.retry_after)
        .map(|s| s.saturating_mul(1000))
}

fn retryable(e: &Error) -> bool {
    transient(e) && cooldown(e).is_none_or(|ms| ms <= 10_000)
}

impl Filesystem<'_> {
    async fn delay(&self, method: Method, ms: u64) -> Result<(), Error> {
        let wait = self.api.host.clock.sleep_ms(ms);
        if method == Method::Post
            && let Some(cancel) = self.api.host.read_cancel()
        {
            use futures::future::{Either, select};
            if let Either::Left(_) = select(cancel, wait).await {
                return Err(crate::HostError::Cancelled.into());
            }
        } else {
            wait.await;
        }
        Ok(())
    }

    /// Fast retries are per request. Give a stalled transfer back to the
    /// ordered consumer instead of spending three timeouts on the old size.
    pub(super) async fn transfer(
        &self,
        req: &mut Req,
        adaptive: bool,
    ) -> Result<HttpResponse, Error> {
        let mut backoff = Backoff::new();
        for _ in 0..2 {
            let start = self.api.host.now_ms();
            let err = match self.api.send_ref(req).await {
                Ok(response) => return Ok(response),
                Err(e) if retryable(&e) => e,
                Err(e) => return Err(e),
            };
            if adaptive && self.api.host.now_ms().saturating_sub(start) >= req.timeout_ms / 2 {
                return Err(err);
            }
            self.delay(
                req.method,
                cooldown(&err).unwrap_or_else(|| backoff.next_delay()),
            )
            .await?;
        }
        self.api.send_ref(req).await
    }

    /// Stop admitting speculative requests on the first persistent failure.
    /// Already-started requests still deliver their results in order. A
    /// queued upload owns any data it has pulled from the source, including
    /// a part still being read when the network changes.
    pub(super) async fn pump(
        &self,
        route: Route<'_>,
        range: Range<u64>,
        mut prepare: impl AsyncFnMut(usize) -> Result<Vec<u8>, Error>,
        mut deliver: impl AsyncFnMut(u64, Vec<u8>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let host = &self.api.host;
        let rate = route.rate(self);
        let mut pos = range.start;
        loop {
            let start = host.now_ms();
            let Window { width, part } = rate.window(start);
            let count = if width == 1 { 1 } else { 4 * width };
            let first = pos;
            let end = range.end.min(pos + part * count as u64);
            let stop = Cell::new(false);
            let paused = &stop;
            let requests = stream::try_unfold(
                (Some(first), &mut prepare),
                move |(at, prepare)| async move {
                    let Some(at) = at.filter(|_| !paused.get()) else {
                        return Ok::<_, Error>(None);
                    };
                    // Emit one request even for an empty file, to check the revision.
                    let next = (at + part).min(end);
                    let span = at..next;
                    let body = prepare((next - at) as usize).await?;
                    let mut req = route.request(&self.path, &span, body)?;
                    let send = async move {
                        let result = if paused.get() {
                            Part::Recover(Box::new(req), None)
                        } else {
                            match self.transfer(&mut req, true).await {
                                Ok(response) => Part::Complete(route.accept(&span, response)?),
                                Err(e) if retryable(&e) => {
                                    paused.set(true);
                                    Part::Recover(Box::new(req), Some(e))
                                }
                                Err(e) => return Err(e),
                            }
                        };
                        Ok((span, result))
                    };
                    Ok(Some((send, ((next < end).then_some(next), prepare))))
                },
            )
            .try_buffered(width);
            futures::pin_mut!(requests);
            while let Some((span, part)) = requests.try_next().await? {
                pos = span.end;
                match part {
                    Part::Complete(bytes) => deliver(pos, bytes).await?,
                    Part::Recover(req, err) => {
                        self.recover(route, span, *req, err, &mut deliver).await?
                    }
                }
            }
            if !stop.get() {
                rate.observe(start, host.now_ms(), pos - first);
            }
            if pos == range.end {
                return Ok(());
            }
        }
    }

    /// Retry in order with one small request at a time. Reset the retry
    /// budget only after making progress. Preserve the original attempt ID
    /// throughout, so a delayed reply can never attach a different source.
    async fn recover(
        &self,
        route: Route<'_>,
        span: Range<u64>,
        req: Req,
        mut error: Option<Error>,
        deliver: &mut impl AsyncFnMut(u64, Vec<u8>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let host = &self.api.host;
        let rate = route.rate(self);
        let mut at = span.start;
        let mut retries = 0;
        let mut backoff = Backoff::new();
        loop {
            if let Some(e) = error.take() {
                if retries >= 5 || !retryable(&e) {
                    return Err(e);
                }
                retries += 1;
                let jitter = backoff.next_delay();
                let ms = cooldown(&e).map_or(jitter, |base| base + jitter.min(500));
                self.delay(req.method, ms).await?;
                rate.slow_start(host.now_ms());
            }
            let start = host.now_ms();
            let next = (at + rate.window(start).part).min(span.end);
            let bytes = if req.method == Method::Put {
                req.body[(at - span.start) as usize..(next - span.start) as usize].to_vec()
            } else {
                Vec::new()
            };
            let mut piece = route.request(&self.path, &(at..next), bytes)?;
            let response = match self.api.send_ref(&mut piece).await {
                Ok(value) => value,
                Err(e) => {
                    if next - at <= MIN_PART
                        && host.now_ms().saturating_sub(start) >= piece.timeout_ms / 2
                    {
                        return Err(e);
                    }
                    error = Some(e);
                    continue;
                }
            };
            let data = route.accept(&(at..next), response)?;
            deliver(next, data).await?;
            rate.observe(start, host.now_ms(), next - at);
            if next == span.end {
                return Ok(());
            }
            at = next;
            retries = 0;
            backoff.reset();
        }
    }
}
