//! Authenticated access to operator-configured, server-readable files.
//!
//! These libraries are separate from encrypted Sync spaces. Files, names,
//! trash and history are plaintext at the host. Nothing enters the local
//! encrypted tree, outbox or caches. Always disclose the selected mode in
//! a client before sending data to a library.

pub use fsync_proto::filesystem::*;

use crate::api::{Api, Req};
use crate::host::Method;
use crate::{Error, ProtoErrorCode, Sync};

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
        let req = Req::new(Method::Post, format!("{}/read", self.path))
            .json(&read)?
            .cancellable_read();
        let res = self.api.send(req).await?;
        if res.body.len() != read.length as usize
            || res.header("content-type") != Some("application/octet-stream")
        {
            return Err(Error::Protocol("unexpected library range response".into()));
        }
        Ok(res.body)
    }

    /// Send at most [`PART`] consecutive bytes and return the durable offset.
    /// An identical part may be replayed after a lost reply. A different
    /// device cannot use this handle. Query [`Action::UploadStatus`] to resume.
    pub async fn part(&self, upload: &str, offset: u64, bytes: Vec<u8>) -> Result<u64, Error> {
        if upload.len() != 32
            || !upload.bytes().all(|b| b.is_ascii_hexdigit())
            || bytes.is_empty()
            || bytes.len() > PART as usize
            || offset > MAX_SIZE - bytes.len() as u64
        {
            return Err(Error::InvalidArgument("Invalid upload part.".into()));
        }
        let end = offset + bytes.len() as u64;
        let req = Req::new(
            Method::Put,
            format!("{}/uploads/{upload}/{offset}", self.path),
        )
        .octets(bytes);
        match self.api.json_resp(req).await? {
            Reply::Upload {
                upload: returned,
                offset: next,
            } if returned == upload && (end..=MAX_SIZE).contains(&next) => Ok(next),
            _ => Err(Error::Protocol("unexpected library upload response".into())),
        }
    }
}
