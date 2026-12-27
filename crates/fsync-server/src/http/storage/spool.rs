//! Admission of upload bodies and their scratch files (S-10.6.3).
//!
//! A body reaches local disk before its request MAC can be checked, so every
//! request first reserves the most bytes it can write. The reservation is owned
//! by the scratch file and returns only after that file is closed and removed.
//! Requests over a limit wait briefly without reading their body, then fail
//! with a retryable error.

use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{ErrorKind, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::runtime::time::Instant;
use axum::body::{Body, BodyDataStream, HttpBody};
use bytes::Bytes;
use fsync_proto::ErrorCode;
use futures_util::StreamExt;
#[cfg(not(target_arch = "wasm32"))]
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Notify;

use crate::config::UploadConfig;
use crate::error::{ApiError, ApiResult};

/// Smooths bursts while leaving most of the client's 60 second deadline.
const MAX_WAIT: Duration = Duration::from_secs(5);
/// A body must deliver this much, or end, within each idle period.
const MIN_PROGRESS: usize = 64 << 10;

/// Upload capacity of this process. Independent of the store, so each replica
/// protects its own scratch disk.
pub struct Uploads(Arc<Shared>);

struct Shared {
    limits: Limits,
    state: Mutex<State>,
    freed: Notify,
}

struct Limits {
    bytes: u64,
    uploads: usize,
    per_account: usize,
}

#[derive(Default)]
struct State {
    bytes: u64,
    uploads: usize,
    waiting: usize,
    draining: usize,
    declined: u64,
    objects: ObjectActivity,
    accounts: HashMap<[u8; 32], Usage>,
}

/// No account or request identifiers are exposed in process diagnostics.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UploadActivity {
    pub bytes: u64,
    pub capacity: u64,
    pub active: usize,
    pub limit: usize,
    pub waiting: usize,
    pub draining: usize,
    pub declined: u64,
    pub objects: ObjectActivity,
}

/// Cumulative wall time for completed steps of shared object uploads.
/// Durations across concurrent requests overlap. A group is at most one
/// metadata publication, except for the shorter prefix after a failure.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ObjectActivity {
    pub groups: u64,
    pub wait_us: u64,
    pub prepare_us: u64,
    pub put_us: u64,
    pub publish_us: u64,
}

pub(crate) enum ObjectPhase {
    Wait,
    Prepare,
    Put,
    Publish,
}

#[derive(Default)]
struct Usage {
    bytes: u64,
    uploads: usize,
    waiting: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Full {
    Account,
    Process,
}

impl From<Full> for ApiError {
    fn from(full: Full) -> Self {
        match full {
            Full::Account => ApiError::new(ErrorCode::RateLimited)
                .detail("too many concurrent uploads for this account")
                .retry_after(1),
            Full::Process => ApiError::unavailable().detail("upload capacity is in use"),
        }
    }
}

impl State {
    fn admit(&mut self, limits: &Limits, account: [u8; 32], bytes: u64) -> Result<(), Full> {
        let used = self
            .accounts
            .get(&account)
            .map_or((0, 0), |u| (u.uploads, u.bytes));
        // Half the space stays available to others. A single request may use
        // more so that a small budget still accepts every request that fits.
        if used.0 >= limits.per_account
            || (used.0 > 0 && used.1.saturating_add(bytes) > limits.bytes / 2)
        {
            return Err(Full::Account);
        }
        if self.uploads >= limits.uploads || self.bytes.saturating_add(bytes) > limits.bytes {
            return Err(Full::Process);
        }
        self.uploads += 1;
        self.bytes += bytes;
        let usage = self.accounts.entry(account).or_default();
        usage.uploads += 1;
        usage.bytes += bytes;
        Ok(())
    }

    fn update(&mut self, account: &[u8; 32], f: impl FnOnce(&mut Usage)) {
        if let Some(usage) = self.accounts.get_mut(account) {
            f(usage);
            if usage.uploads == 0 && usage.waiting == 0 {
                self.accounts.remove(account);
            }
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Capacity held by one upload.
pub(crate) struct Permit {
    shared: Arc<Shared>,
    account: [u8; 32],
    bytes: u64,
    /// Whether the disk space is available again.
    freed: bool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.uploads -= 1;
        if self.freed {
            state.bytes -= self.bytes;
        }
        let bytes = self.bytes;
        state.update(&self.account, |u| {
            u.uploads -= 1;
            u.bytes -= bytes;
        });
        drop(state);
        self.shared.freed.notify_waiters();
    }
}

/// A place in the bounded queue, also given up on disconnect.
pub(super) struct Waiting<'a> {
    shared: &'a Shared,
    account: [u8; 32],
    draining: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.waiting -= 1;
        if self.draining {
            state.draining -= 1;
        }
        state.update(&self.account, |u| u.waiting -= 1);
    }
}

impl Uploads {
    /// `cfg` has passed [`crate::Config::validate`].
    pub fn new(cfg: &UploadConfig) -> Self {
        Uploads(Arc::new(Shared {
            limits: Limits {
                bytes: cfg.spool_bytes().unwrap_or(0),
                uploads: cfg.max_concurrent,
                per_account: cfg.max_per_account,
            },
            state: Mutex::default(),
            freed: Notify::new(),
        }))
    }

    /// Scratch bytes reserved and uploads admitted at this moment.
    pub fn usage(&self) -> (u64, usize) {
        let state = self.0.state();
        (state.bytes, state.uploads)
    }

    pub fn activity(&self) -> UploadActivity {
        let state = self.0.state();
        UploadActivity {
            bytes: state.bytes,
            capacity: self.0.limits.bytes,
            active: state.uploads,
            limit: self.0.limits.uploads,
            waiting: state.waiting - state.draining,
            draining: state.draining,
            declined: state.declined,
            objects: state.objects,
        }
    }

    pub(crate) async fn measure<T>(&self, phase: ObjectPhase, step: impl Future<Output = T>) -> T {
        let start = Instant::now();
        let result = step.await;
        let elapsed = start.elapsed().as_micros() as u64;
        let stats = &mut self.0.state().objects;
        match phase {
            ObjectPhase::Wait => stats.wait_us += elapsed,
            ObjectPhase::Prepare => {
                stats.groups += 1;
                stats.prepare_us += elapsed;
            }
            ObjectPhase::Put => stats.put_us += elapsed,
            ObjectPhase::Publish => stats.publish_us += elapsed,
        }
        result
    }

    /// Reuse a bounded queue slot for a best-effort discard. A saturated
    /// queue cannot create another unbounded set of request-body readers.
    pub(super) fn decline(&self, account: [u8; 32]) -> Option<Waiting<'_>> {
        self.queue(account, true)
    }

    fn try_admit(&self, account: [u8; 32], bytes: u64) -> Result<Permit, Full> {
        self.0
            .state()
            .admit(&self.0.limits, account, bytes)
            .map(|()| Permit {
                shared: self.0.clone(),
                account,
                bytes,
                freed: true,
            })
    }

    /// Compact requests already hold their bounded body and may have
    /// acquired file stripes. Never wait behind a staged upload here.
    pub(crate) fn admit_commit(&self, account: [u8; 32], bytes: u64) -> ApiResult<Permit> {
        if bytes > self.0.limits.bytes {
            return Err(ApiError::new(ErrorCode::BatchTooLarge));
        }
        Ok(self.try_admit(account, bytes)?)
    }

    fn queue(&self, account: [u8; 32], draining: bool) -> Option<Waiting<'_>> {
        let mut state = self.0.state();
        let limits = &self.0.limits;
        if draining {
            state.declined = state.declined.saturating_add(1);
        }
        let own = state.accounts.get(&account).map_or(0, |u| u.waiting);
        if state.waiting >= limits.uploads || own >= limits.per_account {
            return None;
        }
        state.waiting += 1;
        if draining {
            state.draining += 1;
        }
        state.accounts.entry(account).or_default().waiting += 1;
        Some(Waiting {
            shared: &self.0,
            account,
            draining,
        })
    }

    /// Reserves `bytes` of scratch space for one upload of `account`.
    pub(crate) async fn admit(&self, account: [u8; 32], bytes: u64) -> ApiResult<Permit> {
        if bytes > self.0.limits.bytes {
            return Err(ApiError::with_detail(
                ErrorCode::BatchTooLarge,
                format!(
                    "at most {} bytes per upload, send a Content-Length or reserve less",
                    self.0.limits.bytes
                ),
            ));
        }
        let mut full = match self.try_admit(account, bytes) {
            Ok(permit) => return Ok(permit),
            Err(full) => full,
        };
        let Some(_place) = self.queue(account, false) else {
            return Err(full.into());
        };
        let deadline = Instant::now() + MAX_WAIT;
        loop {
            // Register before checking, so a release in between is not missed.
            let mut freed = std::pin::pin!(self.0.freed.notified());
            freed.as_mut().enable();
            match self.try_admit(account, bytes) {
                Ok(permit) => return Ok(permit),
                Err(e) => full = e,
            }
            if crate::runtime::time::timeout_at(deadline, freed)
                .await
                .is_err()
            {
                return Err(full.into());
            }
        }
    }
}

/// A request body that fails when it stops making progress. Only time spent
/// waiting for the client counts, not time spent writing to disk.
pub(crate) struct Upload {
    stream: BodyDataStream,
    length: Option<u64>,
    idle: Duration,
    left: Duration,
    seen: usize,
}

impl Upload {
    pub(crate) fn new(body: Body, cfg: &UploadConfig) -> Self {
        let idle = Duration::from_secs(cfg.idle_timeout_secs);
        Upload {
            length: body.size_hint().upper(),
            stream: body.into_data_stream(),
            idle,
            left: idle,
            seen: 0,
        }
    }

    /// The declared length, enforced by the HTTP layer. None when chunked.
    pub(crate) fn length(&self) -> Option<u64> {
        self.length
    }

    pub(crate) async fn next(&mut self) -> ApiResult<Option<Bytes>> {
        let started = Instant::now();
        let frame = crate::runtime::time::timeout(self.left, self.stream.next())
            .await
            .map_err(|_| ApiError::unavailable().detail("the upload body stalled"))?;
        self.left = self.left.saturating_sub(started.elapsed());
        let Some(frame) = frame else {
            return Ok(None);
        };
        let frame = frame.map_err(|e| ApiError::invalid(format!("reading body: {e}")))?;
        self.seen = self.seen.saturating_add(frame.len());
        if self.seen >= MIN_PROGRESS {
            self.seen = 0;
            self.left = self.idle;
        }
        Ok(Some(frame))
    }
}

/// The path of a scratch file. Dropped after its last file handle.
#[cfg(not(target_arch = "wasm32"))]
struct Scratch {
    path: PathBuf,
    permit: Permit,
    empty: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != ErrorKind::NotFound
        {
            // Startup removes leftovers. Until then, count what still uses space.
            self.permit.freed = self.empty;
            tracing::error!("removing upload spool: {e}");
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
type SpoolFile = tokio::io::BufWriter<tokio::fs::File>;

/// The request's spool file. Closed and removed when dropped, also when the
/// client disconnects and the handler future is dropped.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct Spool {
    open: Option<(SpoolFile, Scratch)>,
    position: Option<u64>,
    /// Bytes this request may still append.
    left: u64,
}

#[cfg(not(target_arch = "wasm32"))]
fn storage(what: &str, e: std::io::Error) -> ApiError {
    match e.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => {
            tracing::error!("{what} upload spool: {e}");
            ApiError::unavailable()
        }
        _ => ApiError::internal(format!("{what} upload spool: {e}")),
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Spool {
    pub(super) async fn create(dir: PathBuf, permit: Permit) -> ApiResult<Spool> {
        let r = crate::ids::random_bytes::<16>()?;
        let path = dir.join(format!("upload-{}", hex::encode(r)));
        let left = permit.bytes;
        // If the request is cancelled here, the task still owns the file and
        // its reservation, and drops both once the open completes.
        let (file, scratch) = crate::runtime::blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?;
            let scratch = Scratch {
                path,
                permit,
                empty: false,
            };
            Ok((file, scratch))
        })
        .await
        .map_err(|e| ApiError::internal(format!("upload spool task: {e}")))?
        .map_err(|e| storage("creating", e))?;
        let file = tokio::io::BufWriter::with_capacity(128 * 1024, tokio::fs::File::from_std(file));
        Ok(Spool {
            open: Some((file, scratch)),
            position: None,
            left,
        })
    }

    fn file(&mut self) -> ApiResult<&mut SpoolFile> {
        match &mut self.open {
            Some((file, _)) => Ok(file),
            None => Err(ApiError::internal("upload spool is closed")),
        }
    }

    pub(super) async fn append(&mut self, b: &[u8]) -> ApiResult<()> {
        self.left = self
            .left
            .checked_sub(b.len() as u64)
            .ok_or_else(|| ApiError::internal("upload exceeds its spool reservation"))?;
        self.position = None;
        self.file()?
            .write_all(b)
            .await
            .map_err(|e| storage("writing", e))
    }

    pub(super) async fn read(&mut self, offset: u64, len: u64) -> ApiResult<Bytes> {
        // All appends precede the request MAC check. Verified ranges are
        // contiguous, even across duplicate chunks and staging batches.
        let seek = self.position != Some(offset);
        let file = self.file()?;
        if seek {
            file.seek(SeekFrom::Start(offset))
                .await
                .map_err(|e| storage("reading", e))?;
        }
        let n = usize::try_from(len).map_err(|_| ApiError::internal("spool range"))?;
        let mut buf = vec![0u8; n];
        file.read_exact(&mut buf)
            .await
            .map_err(|e| storage("reading", e))?;
        self.position = Some(offset + len);
        Ok(Bytes::from(buf))
    }

    /// Removes the file and returns its capacity before the client hears back,
    /// so its next request does not compete with this one.
    pub(super) async fn close(mut self) {
        if let Some((file, scratch)) = self.open.take() {
            remove(file, scratch).await;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Spool {
    fn drop(&mut self) {
        if let Some((file, scratch)) = self.open.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => {
                    rt.spawn(remove(file, scratch));
                }
                Err(_) => {
                    drop(file);
                    drop(scratch);
                }
            }
        }
    }
}

/// A cancelled write keeps running on the blocking pool with its own handle, and
/// an unlinked file uses space until the last handle closes. Wait for it first.
#[cfg(not(target_arch = "wasm32"))]
async fn remove(file: SpoolFile, mut scratch: Scratch) {
    let file = file.into_inner().into_std().await;
    let _ = crate::runtime::blocking(move || {
        // Discard dirty pages instead of flushing them on close, as NFS does.
        scratch.empty = file.set_len(0).is_ok();
        drop(file);
        drop(scratch);
    })
    .await;
}

#[cfg(target_arch = "wasm32")]
#[path = "memory.rs"]
mod memory;
#[cfg(target_arch = "wasm32")]
pub(super) use memory::Spool;

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const A: [u8; 32] = [1; 32];
    const B: [u8; 32] = [2; 32];

    fn uploads(max_concurrent: usize, max_per_account: usize) -> Uploads {
        Uploads::new(&UploadConfig {
            spool_size: "64MiB".into(),
            max_concurrent,
            max_per_account,
            idle_timeout_secs: 1,
        })
    }

    #[test]
    fn limits_apply_per_account_and_process() {
        let u = uploads(3, 2);
        let a1 = u.try_admit(A, 1).unwrap();
        let _a2 = u.try_admit(A, 1).unwrap();
        assert_eq!(u.try_admit(A, 1).err(), Some(Full::Account));
        let _b1 = u.try_admit(B, 1).unwrap();
        assert_eq!(u.try_admit(B, 1).err(), Some(Full::Process));
        drop(a1);
        assert_eq!(u.usage(), (2, 2));
        u.try_admit(B, 1).unwrap();
    }

    #[test]
    fn one_account_cannot_accumulate_all_scratch_space() {
        let u = uploads(100, 100);
        // Alone, one request may use everything.
        drop(u.try_admit(A, 64 * MIB).unwrap());
        let _a = u.try_admit(A, 30 * MIB).unwrap();
        assert_eq!(u.try_admit(A, 3 * MIB).err(), Some(Full::Account));
        let _b = u.try_admit(B, 34 * MIB).unwrap();
        assert_eq!(u.try_admit([3; 32], 1).err(), Some(Full::Process));
        assert_eq!(u.try_admit(A, u64::MAX).err(), Some(Full::Account));
    }

    #[tokio::test]
    async fn waiters_are_bounded_woken_and_forgotten() {
        let u = uploads(1, 1);
        let held = u.admit(A, 1).await.unwrap();
        let mut waiting = Box::pin(u.admit(B, 1));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        // The queue is full: fail at once.
        let e = u.admit(B, 1).await.err().unwrap();
        assert_eq!(e.code(), &ErrorCode::Unavailable);
        assert_eq!(e.retry_after_header(), Some(1));
        drop(held);
        let permit = waiting.await.unwrap();
        // A cancelled waiter leaves its place.
        let mut cancelled = Box::pin(u.admit(A, 1));
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        drop(cancelled);
        drop(permit);
        let state = u.0.state();
        assert_eq!((state.waiting, state.uploads, state.bytes), (0, 0, 0));
        assert!(state.accounts.is_empty());
    }

    #[tokio::test]
    async fn declined_uploads_cannot_bypass_the_queue_limit() {
        let u = uploads(2, 1);
        let _active = u.admit(A, MIB).await.unwrap();
        let discard = u.decline(A).unwrap();
        assert!(u.decline(A).is_none());
        let mut waiting = Box::pin(u.admit(B, 64 * MIB));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert!(u.decline([3; 32]).is_none());
        let a = u.activity();
        assert_eq!((a.waiting, a.draining, a.declined), (1, 1, 3));
        assert_eq!(
            (a.active, a.limit, a.bytes, a.capacity),
            (1, 2, MIB, 64 * MIB)
        );
        drop(discard);
        drop(waiting);
        let a = u.activity();
        assert_eq!((a.waiting, a.draining, a.declined), (0, 0, 3));
        assert!(u.decline(B).is_some());
    }

    #[tokio::test]
    async fn capacity_returns_only_after_the_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let u = uploads(4, 4);
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        let permit = u.admit(A, 8 * MIB).await.unwrap();
        let mut spool = Spool::create(dir.path().into(), permit).await.unwrap();
        spool.append(&[7; 1 << 20]).await.unwrap();
        assert_eq!(spool.read(3, 2).await.unwrap(), Bytes::from_static(&[7, 7]));
        assert_eq!((u.usage(), files()), ((8 * MIB, 1), 1));
        // Never write more than was reserved.
        let big = vec![0; 8 << 20];
        assert!(spool.append(&big).await.is_err());
        spool.close().await;
        assert_eq!((u.usage(), files()), ((0, 0), 0));

        // Cancel an open and a write that may still be running.
        for polls in 0..4 {
            let permit = u.admit(A, 8 * MIB).await.unwrap();
            let dir = dir.path().to_path_buf();
            let mut work = Box::pin(async {
                let mut spool = Spool::create(dir, permit).await.unwrap();
                spool.append(&big).await.unwrap();
            });
            for _ in 0..polls {
                let _ = futures_util::poll!(&mut work);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            drop(work);
            while u.usage() != (0, 0) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(files(), 0);
        }
    }

    #[tokio::test]
    async fn space_that_cannot_be_reclaimed_stays_reserved() {
        let dir = tempfile::tempdir().unwrap();
        let u = uploads(4, 4);
        for (empty, bytes) in [(true, 0), (false, 5)] {
            // Unlinking a directory fails.
            drop(Scratch {
                path: dir.path().into(),
                permit: u.try_admit(A, 5).unwrap(),
                empty,
            });
            assert_eq!(u.usage(), (bytes, 0));
        }
    }

    #[tokio::test]
    async fn trickling_a_body_does_not_extend_its_deadline() {
        let cfg = UploadConfig {
            idle_timeout_secs: 1,
            ..Default::default()
        };
        let body = |size: usize| {
            Body::from_stream(futures_util::stream::unfold(0, move |i| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                (i < 15).then(|| (Ok::<_, std::io::Error>(Bytes::from(vec![0; size])), i + 1))
            }))
        };
        let mut slow = Upload::new(body(1), &cfg);
        assert_eq!(slow.length(), None);
        let e = loop {
            match slow.next().await {
                Ok(frame) => assert!(frame.is_some(), "the trickle was accepted"),
                Err(e) => break e,
            }
        };
        assert_eq!(e.code(), &ErrorCode::Unavailable);
        let mut steady = Upload::new(body(16 << 10), &cfg);
        while steady.next().await.unwrap().is_some() {}
    }
}
