//! Authenticated access to operator-configured, server-readable files.
//!
//! These libraries are separate from encrypted Sync spaces. Files, names,
//! trash and history are plaintext at the host. Nothing enters the local
//! encrypted tree, outbox or caches. Always disclose the selected mode in
//! a client before sending data to a library.

pub use fsync_proto::filesystem::*;

use futures::{StreamExt, TryStreamExt, stream};
use std::ops::Range;

use crate::api::{Api, Req};
use crate::host::Method;
use crate::{ByteSink, ByteSource, Error, ProtoErrorCode, Sync};

mod pace;
#[cfg(test)]
mod tests;
pub(crate) use pace::Rates;

/// Online client for one server-readable directory, scoped to this device.
pub struct Filesystem<'a> {
    api: &'a Api,
    path: String,
}

impl Sync {
    /// Discover only the libraries granted to this account. Old servers
    /// without this optional endpoint behave like an empty installation.
    pub async fn filesystem_spaces(&self) -> Result<Vec<Space>, Error> {
        self.inner.ready_identity()?;
        let response: Result<Vec<Space>, _> = self
            .inner
            .api
            .json_resp(Req::new(Method::Get, "/v1/filesystem"))
            .await;
        match response {
            Err(Error::Server {
                code: ProtoErrorCode::NotFound,
                ..
            }) => Ok(Vec::new()),
            Ok(spaces) if spaces.iter().any(|s| !valid_space(&s.id)) => {
                Err(Error::Protocol("invalid library ID".into()))
            }
            other => other,
        }
    }

    /// Select the ID from [`Self::filesystem_spaces`]. Operations go directly
    /// to the server using the normal authenticated session.
    pub fn filesystem(&self, id: &str) -> Result<Filesystem<'_>, Error> {
        self.inner.ready_identity()?;
        if !valid_space(id) {
            return Err(Error::InvalidArgument("Invalid library ID.".into()));
        }
        Ok(Filesystem {
            api: &self.inner.api,
            path: format!("/v1/filesystem/{id}"),
        })
    }
}

impl Filesystem<'_> {
    /// Perform a typed metadata action, including upload reservation and
    /// conditional publication. Retry a conflicting [`Action::Finish`] with
    /// a fresh name in `copy_as` to keep the staged bytes alongside the edit.
    pub async fn action(&self, action: Action) -> Result<Reply, Error> {
        if action.mutates() {
            return self
                .action_with_key(action, crate::retry::idempotency_key()?)
                .await;
        }
        let req = Req::new(Method::Post, &self.path).json(&action)?;
        self.api.json_resp(req).await
    }

    /// Supply a fresh, persisted key if a mutation may need to resume after
    /// a process restart. The original device can replay the same request
    /// for one day. Do not reuse a key for a different request.
    pub async fn action_with_key(&self, action: Action, key: String) -> Result<Reply, Error> {
        if !action.mutates()
            || !(1..=255).contains(&key.len())
            || !key.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(Error::InvalidArgument(
                "Expected a filesystem mutation and a valid idempotency key.".into(),
            ));
        }
        let req = Req::new(Method::Post, &self.path).json(&action)?.idem(key);
        match self.api.json_resp(req.clone()).await {
            Err(Error::Offline) => {
                let delay = crate::retry::Backoff::new().next_delay();
                self.api.host.clock.sleep_ms(delay).await;
                self.api.json_resp(req).await
            }
            result => result,
        }
    }

    /// Retry just this immutable range or replayable part. A sibling that
    /// already succeeded never has to pass through the network again.
    async fn transfer(&self, mut req: Req) -> Result<crate::HttpResponse, Error> {
        let mut backoff = crate::retry::Backoff::new();
        for _ in 0..2 {
            let err = match self.api.send_ref(&mut req).await {
                Ok(response) => return Ok(response),
                Err(e) if transient(&e) => e,
                Err(e) => return Err(e),
            };
            let delay = err
                .problem()
                .and_then(|p| p.retry_after)
                .map(|s| s.saturating_mul(1000))
                .unwrap_or_else(|| backoff.next_delay());
            // Surface long cooldowns instead of retrying before the server permits it.
            if delay > 10_000 {
                return Err(err);
            }
            let wait = self.api.host.clock.sleep_ms(delay);
            if req.method == Method::Post
                && let Some(cancel) = self.api.host.read_cancel()
            {
                use futures::future::{Either, select};
                if let Either::Left(_) = select(cancel, wait).await {
                    return Err(crate::HostError::Cancelled.into());
                }
            } else {
                wait.await;
            }
        }
        self.api.send(req).await
    }

    /// Read an exact byte range, pinned to a single file revision. Multiple
    /// calls with the same target cannot combine different observed versions.
    pub async fn read(&self, read: Read) -> Result<Vec<u8>, Error> {
        if read.length > PART || read.offset > MAX_SIZE - u64::from(read.length) {
            return Err(Error::InvalidArgument("Invalid file range.".into()));
        }
        let req = Req::new(Method::Post, format!("{}/read", self.path))
            .json(&read)?
            .cancellable_read();
        let res = self.transfer(req).await?;
        if res.body.len() != read.length as usize
            || res.header("content-type") != Some("application/octet-stream")
        {
            return Err(Error::Protocol("unexpected library range response".into()));
        }
        Ok(res.body)
    }

    /// Download a half-open range directly into an ordered sink. Requests
    /// overlap, but at most [`IN_FLIGHT`] parts are retained at a time. Even
    /// an empty range checks the revision and access with the server.
    /// Discard the partial output if the file changes or any read fails.
    pub async fn read_to(
        &self,
        target: Target,
        version: Option<u64>,
        range: Range<u64>,
        sink: &mut (impl ByteSink + ?Sized),
    ) -> Result<u64, Error> {
        if range.start > range.end || range.end > MAX_SIZE {
            return Err(Error::InvalidArgument("Invalid file range.".into()));
        }
        let total = range.end - range.start;
        self.api
            .file_rates
            .download
            .stream(&self.api.host, range, async |range, width| {
                let total = range.end - range.start;
                let mut reads = stream::iter(0..total.div_ceil(u64::from(PART)).max(1))
                    .map(|i| {
                        let offset = range.start + i * u64::from(PART);
                        self.read(Read {
                            target,
                            version,
                            offset,
                            length: (range.end - offset).min(u64::from(PART)) as u32,
                        })
                    })
                    .buffered(width);
                while let Some(bytes) = reads.next().await {
                    let bytes = bytes?;
                    if !bytes.is_empty() {
                        sink.write(&bytes).await?;
                    }
                }
                Ok(())
            })
            .await?;
        Ok(total)
    }

    /// Send at most [`PART`] consecutive bytes and return the durable offset.
    /// An identical part may be replayed after a lost reply. A different
    /// device cannot use this handle. Query [`Action::UploadStatus`] to resume.
    pub async fn part(&self, upload: &str, offset: u64, bytes: Vec<u8>) -> Result<u64, Error> {
        if !valid_token(upload)
            || bytes.is_empty()
            || bytes.len() > PART as usize
            || offset > MAX_SIZE - bytes.len() as u64
        {
            return Err(Error::InvalidArgument("Invalid upload part.".into()));
        }
        self.put_part(upload, upload, offset, bytes).await
    }

    async fn put_part(
        &self,
        upload: &str,
        path: &str,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<u64, Error> {
        let end = offset + bytes.len() as u64;
        let req = Req::new(
            Method::Put,
            format!("{}/uploads/{path}/{offset}", self.path),
        )
        .octets(bytes);
        let response = self.transfer(req).await?;
        match serde_json::from_slice(&response.body)
            .map_err(|e| Error::Protocol(format!("response: {e}")))?
        {
            Reply::Upload {
                upload: returned,
                offset: next,
            } if returned == upload && (end..=MAX_SIZE).contains(&next) => Ok(next),
            _ => Err(Error::Protocol("unexpected library upload response".into())),
        }
    }

    /// Send exactly the bytes of a nonempty half-open file range, starting
    /// at the source's current position. The server still exposes only a
    /// contiguous durable prefix. After an interruption, query
    /// [`Action::UploadStatus`] and verify that prefix before resuming.
    /// Use [`Self::write_attempt`] for progress and efficient retries.
    pub async fn write_from(
        &self,
        upload: &str,
        range: Range<u64>,
        source: &mut (impl ByteSource + ?Sized),
    ) -> Result<u64, Error> {
        let attempt = UploadAttempt {
            start: range.start,
            id: crate::retry::idempotency_key()?,
        };
        self.write_attempt(upload, range, source, &attempt, |_| {})
            .await
    }

    /// Resume the same source from the last reported position without
    /// resending acknowledged parts. Reuse the attempt only for the same
    /// source, keeping its initial start offset fixed. Advance the source
    /// and range together. Progress reports absolute durable file positions.
    pub async fn write_attempt(
        &self,
        upload: &str,
        range: Range<u64>,
        source: &mut (impl ByteSource + ?Sized),
        attempt: &UploadAttempt,
        mut progress: impl FnMut(u64),
    ) -> Result<u64, Error> {
        if !valid_token(upload)
            || !valid_token(&attempt.id)
            || range.is_empty()
            || range.end > MAX_SIZE
            || range.start < attempt.start
            || !(range.start - attempt.start).is_multiple_of(u64::from(PART))
        {
            return Err(Error::InvalidArgument("Invalid upload stream.".into()));
        }
        let path = format!("{upload}/{}/{}", attempt.start, attempt.id);
        let path = path.as_str();
        let end = range.end;
        self.api
            .file_rates
            .upload
            .stream(&self.api.host, range, async |range, width| {
                // Reading one source in order avoids concurrent seeks. The transport
                // can send previous parts while the source fills the next buffer.
                let writes = stream::try_unfold(
                    (&mut *source, range.start),
                    |(source, offset)| async move {
                        if offset == range.end {
                            return Ok::<_, Error>(None);
                        }
                        let len = (range.end - offset).min(u64::from(PART)) as usize;
                        let mut bytes = vec![0; len];
                        let mut pos = 0;
                        while pos < len {
                            let n = source.read(&mut bytes[pos..]).await?;
                            if n == 0 || n > len - pos {
                                return Err(Error::InvalidArgument(
                                    "Incomplete upload part.".into(),
                                ));
                            }
                            pos += n;
                        }
                        let next = offset + len as u64;
                        let send = async move {
                            let confirmed = self.put_part(upload, path, offset, bytes).await?;
                            if confirmed > end {
                                return Err(Error::Protocol("unexpected upload offset".into()));
                            }
                            // A replay can report a longer prefix. Verify every intervening
                            // part byte-for-byte before reporting its progress.
                            Ok(next)
                        };
                        Ok(Some((send, (source, next))))
                    },
                )
                .try_buffered(width);
                futures::pin_mut!(writes);
                while let Some(position) = writes.try_next().await? {
                    progress(position);
                }
                Ok(())
            })
            .await?;
        Ok(end)
    }
}

fn valid_token(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn transient(e: &Error) -> bool {
    matches!(e, Error::Offline)
        || matches!(
            e.code(),
            Some(ProtoErrorCode::Unavailable | ProtoErrorCode::RateLimited)
        )
}
