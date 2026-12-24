//! Authenticated access to operator-configured, server-readable files.
//!
//! These libraries are separate from encrypted Sync spaces. Files, names,
//! trash and history are plaintext at the host. Nothing enters the local
//! encrypted tree, outbox or caches. Always disclose the selected mode in
//! a client before sending data to a library.

pub use fsync_proto::filesystem::*;

use std::ops::Range;

use crate::api::{Api, Req};
use crate::host::Method;
use crate::{ByteSink, ByteSource, Error, ProtoErrorCode, Sync};

mod pace;
mod pipeline;
use pipeline::Route;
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

    /// Read an exact byte range, pinned to a single file revision. Multiple
    /// calls with the same target cannot combine different observed versions.
    pub async fn read(&self, read: Read) -> Result<Vec<u8>, Error> {
        if read.length > PART || read.offset > MAX_SIZE - u64::from(read.length) {
            return Err(Error::InvalidArgument("Invalid file range.".into()));
        }
        let mut req = Req::new(Method::Post, format!("{}/read", self.path))
            .json(&read)?
            .cancellable_read();
        let res = self.transfer(&mut req, false).await?;
        pipeline::read_bytes(res, u64::from(read.length))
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
        self.pump(
            Route::Read { target, version },
            range,
            async |_| Ok(Vec::new()),
            async |_, bytes: Vec<u8>| {
                if !bytes.is_empty() {
                    sink.write(&bytes).await?;
                }
                Ok(())
            },
        )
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
        let end = offset + bytes.len() as u64;
        let mut req = Req::new(
            Method::Put,
            format!("{}/uploads/{upload}/{offset}", self.path),
        )
        .octets(bytes);
        let response = self.transfer(&mut req, false).await?;
        pipeline::ack(response, upload, end, MAX_SIZE)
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
        {
            return Err(Error::InvalidArgument("Invalid upload stream.".into()));
        }
        let path = format!("{upload}/{}/{}", attempt.start, attempt.id);
        let end = range.end;
        self.pump(
            Route::Write {
                upload,
                path: &path,
                end,
            },
            range,
            async |len: usize| {
                let mut bytes = vec![0; len];
                let mut pos = 0;
                while pos < len {
                    let n = source.read(&mut bytes[pos..]).await?;
                    if n == 0 || n > len - pos {
                        return Err(Error::InvalidArgument("Incomplete upload part.".into()));
                    }
                    pos += n;
                }
                Ok(bytes)
            },
            async |next, _| {
                progress(next);
                Ok(())
            },
        )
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
