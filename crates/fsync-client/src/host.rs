//! Host interface (client.md C-2): HTTP and realtime transports, the local store, the
//! clock and ID tokens, and their type erasure into [`Host`].
//!
//! Every trait uses native `async fn` without `Send` bounds (C-2.1): the core is
//! single-threaded and never spawns tasks.

use std::cell::RefCell;
use std::rc::Rc;

use futures::future::{FutureExt, LocalBoxFuture, Shared, poll_fn};

/// HTTP method (C-2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `DELETE`.
    Delete,
}

impl Method {
    /// The method token (as covered by the request MAC, C-7.2).
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }
}

/// One HTTP request (C-2.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    /// Method.
    pub method: Method,
    /// Absolute URL.
    pub url: String,
    /// Headers in order; names lowercase.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
    /// Per-request timeout.
    pub timeout_ms: u64,
}

impl HttpRequest {
    /// The first header named `name` (lowercase).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP response (C-2.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// Status code.
    pub status: u16,
    /// Headers; names lowercased by the transport.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The first header named `name` (lowercase).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Transport failure (C-2.2). Any HTTP status is a response, not an error.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// Connect failure, DNS, offline.
    #[error("network unavailable: {0}")]
    Unavailable(String),
    /// Timed out.
    #[error("timed out")]
    Timeout,
    /// Reset mid-request: outcome unknown.
    #[error("connection broken: {0}")]
    Broken(String),
    /// Not supported by this host (e.g. no realtime).
    #[error("not supported")]
    Unsupported,
}

/// HTTP and realtime transport (C-2.2).
pub trait Transport {
    /// True when the host already knows this device is offline. This
    /// hint only avoids signing a conditional write before reconnecting.
    /// A false result never establishes that a request was delivered.
    fn offline_hint(&self) -> bool {
        false
    }

    /// One HTTP exchange. Any HTTP status is `Ok(response)`; only transport failures are
    /// `Err`. Transports MUST NOT follow redirects for anything but `GET` and MUST surface
    /// `307` to the core.
    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError>;

    /// The realtime connection type.
    type Realtime: RealtimeConnection + 'static;

    /// Opens a WebSocket to `url` (`ws://` or `wss://`) with subprotocol `fsync.v1`.
    /// Hosts without realtime return `Err(Unsupported)`; the core then long-polls.
    async fn connect_realtime(&self, url: &str) -> Result<Self::Realtime, TransportError>;
}

/// A realtime WebSocket connection (C-2.3).
pub trait RealtimeConnection {
    /// Sends one binary message. Concurrent with `recv()`.
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError>;
    /// Next binary message; `Ok(None)` when the peer closed. Text messages are `Broken`.
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError>;
    /// Idempotent; a pending `recv()` resolves `Ok(None)`.
    async fn close(&self);
}

/// A table of the local store (C-2.4, C-5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TableId(pub u8);

/// Blob areas (C-2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BlobKind {
    /// Downloaded chunks; evictable.
    Cache = 1,
    /// Encrypted chunks not yet uploaded; never evicted by the store.
    Pending = 2,
    /// Locally built Prolly pages (C-11.1).
    Page = 3,
    /// Verified encrypted file containers and tree pages kept for offline use.
    /// Only the pin manager releases these. Cache eviction never touches them.
    Pinned = 4,
}

/// One content-addressed value in a bounded local blob write.
#[derive(Clone, Copy)]
pub struct BlobWrite<'a> {
    /// The blob's stable identifier.
    pub id: &'a [u8; 32],
    /// Bytes to store, identical on every write of this identifier.
    pub bytes: &'a [u8],
}

/// One write of a [`WriteBatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteOp {
    /// Insert or replace.
    Put {
        /// Table.
        table: TableId,
        /// Key.
        key: Vec<u8>,
        /// Value.
        value: Vec<u8>,
    },
    /// Delete one key.
    Delete {
        /// Table.
        table: TableId,
        /// Key.
        key: Vec<u8>,
    },
    /// Deletes keys `k` with `start <= k < end` in `table`.
    DeleteRange {
        /// Table.
        table: TableId,
        /// Inclusive start.
        start: Vec<u8>,
        /// Exclusive end.
        end: Vec<u8>,
    },
}

/// An atomic group of writes (C-2.4, C-5.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteBatch {
    /// Writes, applied in order.
    pub ops: Vec<WriteOp>,
}

impl WriteBatch {
    /// Adds a put.
    pub fn put(&mut self, table: TableId, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) {
        self.ops.push(WriteOp::Put {
            table,
            key: key.into(),
            value: value.into(),
        });
    }

    /// Adds a delete.
    pub fn delete(&mut self, table: TableId, key: impl Into<Vec<u8>>) {
        self.ops.push(WriteOp::Delete {
            table,
            key: key.into(),
        });
    }

    /// Adds a range delete `[start, end)`.
    pub fn delete_range(
        &mut self,
        table: TableId,
        start: impl Into<Vec<u8>>,
        end: impl Into<Vec<u8>>,
    ) {
        self.ops.push(WriteOp::DeleteRange {
            table,
            start: start.into(),
            end: end.into(),
        });
    }

    /// Appends another batch.
    pub fn extend(&mut self, other: WriteBatch) {
        self.ops.extend(other.ops);
    }

    /// No writes.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Key and value bytes, without a host's own overhead.
    pub(crate) fn bytes(&self) -> u64 {
        self.ops
            .iter()
            .map(|op| match op {
                WriteOp::Put { key, value, .. } => key.len() + value.len(),
                WriteOp::Delete { key, .. } => key.len(),
                WriteOp::DeleteRange { start, end, .. } => start.len() + end.len(),
            } as u64)
            .sum()
    }
}

/// Local store failure (C-2.4).
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// I/O failure.
    #[error("io: {0}")]
    Io(String),
    /// The host exhausted its local storage quota.
    #[error("local storage quota exceeded")]
    QuotaExceeded,
    /// Corrupt or unsupported content.
    #[error("corrupt: {0}")]
    Corrupt(String),
    /// Another process holds the store.
    #[error("locked by another process")]
    Locked,
}

impl StoreError {
    /// A failed read that says nothing about other blobs: a bad sector, or
    /// bytes that no longer pass the host's own check.
    pub(crate) fn unreadable(&self) -> bool {
        matches!(self, Self::Io(_) | Self::Corrupt(_))
    }
}

/// The local replica: an ordered KV store with atomic commits plus a blob area (C-2.4).
pub trait LocalStore {
    /// One value.
    async fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    /// Ascending by key bytes; keys `k` with `start <= k < end` (`end` None = to the end of
    /// the table), at most `limit`.
    async fn scan(
        &self,
        table: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError>;
    /// Atomic and durable when it returns `Ok`. Ops apply in order.
    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError>;
    /// Durable when it returns `Ok`. Overwriting with the same bytes is a no-op.
    async fn blob_put(&self, kind: BlobKind, id: &[u8; 32], bytes: &[u8])
    -> Result<(), StoreError>;
    /// Commit the atomic row batch after or together with these immutable
    /// blobs. On failure the rows must not change. Some blobs may already
    /// have been stored and are safe to write again.
    async fn commit_blobs(
        &self,
        kind: BlobKind,
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> Result<(), StoreError> {
        for blob in blobs {
            self.blob_put(kind, blob.id, blob.bytes).await?;
        }
        if !batch.is_empty() {
            self.commit(batch).await?;
        }
        Ok(())
    }
    /// Optional fast path for replacing evictable cache entries. Atomically
    /// remove `evict` from [`BlobKind::Cache`], store `blobs` in that area,
    /// and commit the size rows in `batch`. Return `Ok(true)` on success,
    /// or leave storage unchanged and return `Ok(false)` to use the normal
    /// write and eviction path. Pending writes and pins never use this hook.
    async fn replace_cache(
        &self,
        _evict: &[[u8; 32]],
        _blobs: &[BlobWrite<'_>],
        _batch: WriteBatch,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }
    /// One blob.
    async fn blob_get(&self, kind: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError>;
    /// Deletes a blob (absent is not an error).
    async fn blob_delete(&self, kind: BlobKind, id: &[u8; 32]) -> Result<(), StoreError>;
    /// Delete blobs no longer referenced by a durable write. A host can
    /// amortize expensive transaction commits across this bounded set.
    async fn blob_delete_many(&self, kind: BlobKind, ids: &[[u8; 32]]) -> Result<(), StoreError> {
        for id in ids {
            self.blob_delete(kind, id).await?;
        }
        Ok(())
    }
    /// Every blob ID of a kind.
    async fn blob_list(&self, kind: BlobKind) -> Result<Vec<[u8; 32]>, StoreError>;
}

/// Time source (C-2.5).
pub trait Clock {
    /// Milliseconds since the Unix epoch, UTC. May jump.
    fn now_unix_ms(&self) -> u64;
    /// Resolves after about `ms` milliseconds.
    async fn sleep_ms(&self, ms: u64);
}

/// Failure of a host callback.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum HostError {
    /// The person cancelled an interactive step (e.g. sign-in).
    #[error("cancelled")]
    Cancelled,
    /// The host ran out of local disk space or reached a filesystem quota.
    /// This is independent of the account's quota on the server.
    #[error("local storage is full")]
    StorageFull,
    /// Any other failure.
    #[error("{0}")]
    Other(String),
}

/// OIDC ID tokens (C-2.6). Sign-in is host work.
pub trait IdTokenSource {
    /// A currently valid ID token. `fresh = true` after `signin_required`: the host MUST
    /// run a new interactive sign-in.
    async fn id_token(&self, fresh: bool) -> Result<String, HostError>;

    /// Token for a normal session open. Hosts with short-lived credentials
    /// can return `None` to try a device proof within the server's sign-in
    /// window. A `signin_required` challenge still calls `id_token(true)`.
    async fn session_id_token(&self) -> Result<Option<String>, HostError> {
        self.id_token(false).await.map(Some)
    }
}

/// A byte source for streaming puts (C-3.5).
pub trait ByteSource {
    /// Expected remaining bytes, if known. Only a performance hint.
    /// Reads, including the final zero-length read, determine the actual size.
    fn size_hint(&self) -> Option<u64> {
        None
    }

    /// Reads up to `buf.len()` bytes; 0 = end.
    fn read<'a>(&'a mut self, buf: &'a mut [u8]) -> LocalBoxFuture<'a, Result<usize, HostError>>;
}

/// Destination for verified bytes from [`crate::ReadStream::read_to`].
/// Implementations must accept the whole slice or return an error. Awaiting
/// capacity here applies backpressure to the read. Only one write runs at once.
pub trait ByteSink {
    /// Append the next verified piece in order.
    fn write<'a>(&'a mut self, bytes: &'a [u8]) -> LocalBoxFuture<'a, Result<(), HostError>>;
}

impl ByteSink for Vec<u8> {
    fn write<'a>(&'a mut self, bytes: &'a [u8]) -> LocalBoxFuture<'a, Result<(), HostError>> {
        self.extend_from_slice(bytes);
        Box::pin(std::future::ready(Ok(())))
    }
}

// ------------------------------------------------------------------ type erasure (C-2.8)

pub(crate) trait DynTransport {
    fn offline_hint(&self) -> bool;
    fn http<'a>(
        &'a self,
        req: HttpRequest,
    ) -> LocalBoxFuture<'a, Result<HttpResponse, TransportError>>;
    fn connect_realtime<'a>(
        &'a self,
        url: &'a str,
    ) -> LocalBoxFuture<'a, Result<Rc<dyn DynRealtime>, TransportError>>;
}

impl<T: Transport> DynTransport for T {
    fn offline_hint(&self) -> bool {
        Transport::offline_hint(self)
    }

    fn http<'a>(
        &'a self,
        req: HttpRequest,
    ) -> LocalBoxFuture<'a, Result<HttpResponse, TransportError>> {
        Box::pin(Transport::http(self, req))
    }

    fn connect_realtime<'a>(
        &'a self,
        url: &'a str,
    ) -> LocalBoxFuture<'a, Result<Rc<dyn DynRealtime>, TransportError>> {
        Box::pin(async move {
            let c = Transport::connect_realtime(self, url).await?;
            Ok(Rc::new(c) as Rc<dyn DynRealtime>)
        })
    }
}

pub(crate) trait DynRealtime {
    fn send(&self, frame: Vec<u8>) -> LocalBoxFuture<'_, Result<(), TransportError>>;
    fn recv(&self) -> LocalBoxFuture<'_, Result<Option<Vec<u8>>, TransportError>>;
    fn close(&self) -> LocalBoxFuture<'_, ()>;
}

impl<R: RealtimeConnection> DynRealtime for R {
    fn send(&self, frame: Vec<u8>) -> LocalBoxFuture<'_, Result<(), TransportError>> {
        Box::pin(RealtimeConnection::send(self, frame))
    }
    fn recv(&self) -> LocalBoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(RealtimeConnection::recv(self))
    }
    fn close(&self) -> LocalBoxFuture<'_, ()> {
        Box::pin(RealtimeConnection::close(self))
    }
}

/// Result of a scan.
pub(crate) type ScanResult = Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError>;

pub(crate) trait DynStore {
    fn get<'a>(
        &'a self,
        table: TableId,
        key: &'a [u8],
    ) -> LocalBoxFuture<'a, Result<Option<Vec<u8>>, StoreError>>;
    fn scan<'a>(
        &'a self,
        table: TableId,
        start: &'a [u8],
        end: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalBoxFuture<'a, ScanResult>;
    fn commit(&self, batch: WriteBatch) -> LocalBoxFuture<'_, Result<(), StoreError>>;
    fn blob_put<'a>(
        &'a self,
        kind: BlobKind,
        id: &'a [u8; 32],
        bytes: &'a [u8],
    ) -> LocalBoxFuture<'a, Result<(), StoreError>>;
    fn commit_blobs<'a>(
        &'a self,
        kind: BlobKind,
        blobs: &'a [BlobWrite<'a>],
        batch: WriteBatch,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>>;
    fn replace_cache<'a>(
        &'a self,
        evict: &'a [[u8; 32]],
        blobs: &'a [BlobWrite<'a>],
        batch: WriteBatch,
    ) -> LocalBoxFuture<'a, Result<bool, StoreError>>;
    fn blob_get<'a>(
        &'a self,
        kind: BlobKind,
        id: &'a [u8; 32],
    ) -> LocalBoxFuture<'a, Result<Option<Vec<u8>>, StoreError>>;
    fn blob_delete<'a>(
        &'a self,
        kind: BlobKind,
        id: &'a [u8; 32],
    ) -> LocalBoxFuture<'a, Result<(), StoreError>>;
    fn blob_delete_many<'a>(
        &'a self,
        kind: BlobKind,
        ids: &'a [[u8; 32]],
    ) -> LocalBoxFuture<'a, Result<(), StoreError>>;
    fn blob_list(&self, kind: BlobKind) -> LocalBoxFuture<'_, Result<Vec<[u8; 32]>, StoreError>>;
}

impl<S: LocalStore> DynStore for S {
    fn get<'a>(
        &'a self,
        table: TableId,
        key: &'a [u8],
    ) -> LocalBoxFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(LocalStore::get(self, table, key))
    }
    fn scan<'a>(
        &'a self,
        table: TableId,
        start: &'a [u8],
        end: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalBoxFuture<'a, ScanResult> {
        Box::pin(LocalStore::scan(self, table, start, end, limit))
    }
    fn commit(&self, batch: WriteBatch) -> LocalBoxFuture<'_, Result<(), StoreError>> {
        Box::pin(LocalStore::commit(self, batch))
    }
    fn blob_put<'a>(
        &'a self,
        kind: BlobKind,
        id: &'a [u8; 32],
        bytes: &'a [u8],
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(LocalStore::blob_put(self, kind, id, bytes))
    }
    fn commit_blobs<'a>(
        &'a self,
        kind: BlobKind,
        blobs: &'a [BlobWrite<'a>],
        batch: WriteBatch,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(LocalStore::commit_blobs(self, kind, blobs, batch))
    }
    fn replace_cache<'a>(
        &'a self,
        evict: &'a [[u8; 32]],
        blobs: &'a [BlobWrite<'a>],
        batch: WriteBatch,
    ) -> LocalBoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(LocalStore::replace_cache(self, evict, blobs, batch))
    }
    fn blob_get<'a>(
        &'a self,
        kind: BlobKind,
        id: &'a [u8; 32],
    ) -> LocalBoxFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(LocalStore::blob_get(self, kind, id))
    }
    fn blob_delete<'a>(
        &'a self,
        kind: BlobKind,
        id: &'a [u8; 32],
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(LocalStore::blob_delete(self, kind, id))
    }
    fn blob_delete_many<'a>(
        &'a self,
        kind: BlobKind,
        ids: &'a [[u8; 32]],
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(LocalStore::blob_delete_many(self, kind, ids))
    }
    fn blob_list(&self, kind: BlobKind) -> LocalBoxFuture<'_, Result<Vec<[u8; 32]>, StoreError>> {
        Box::pin(LocalStore::blob_list(self, kind))
    }
}

pub(crate) trait DynClock {
    fn now_unix_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64) -> LocalBoxFuture<'_, ()>;
}

impl<C: Clock> DynClock for C {
    fn now_unix_ms(&self) -> u64 {
        Clock::now_unix_ms(self)
    }
    fn sleep_ms(&self, ms: u64) -> LocalBoxFuture<'_, ()> {
        Box::pin(Clock::sleep_ms(self, ms))
    }
}

pub(crate) trait DynIdTokenSource {
    fn session_id_token(&self) -> LocalBoxFuture<'_, Result<Option<String>, HostError>>;
    fn id_token(&self, fresh: bool) -> LocalBoxFuture<'_, Result<String, HostError>>;
}

impl<I: IdTokenSource> DynIdTokenSource for I {
    fn session_id_token(&self) -> LocalBoxFuture<'_, Result<Option<String>, HostError>> {
        Box::pin(IdTokenSource::session_id_token(self))
    }
    fn id_token(&self, fresh: bool) -> LocalBoxFuture<'_, Result<String, HostError>> {
        Box::pin(IdTokenSource::id_token(self, fresh))
    }
}

type UploadPreflight =
    dyn Fn(crate::SpaceId, u64) -> LocalBoxFuture<'static, Result<(), crate::Problem>>;

type ReadCancel = Shared<LocalBoxFuture<'static, ()>>;

/// When the client may send encrypted containers for an ongoing local write.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UploadPolicy {
    /// On an online client, overlap large writes with upload. Only durable
    /// containers may leave the device. Publication waits for local commit.
    #[default]
    Automatic,
    /// Defer all uploads until their write is durably in the outbox.
    AfterCommit,
}

/// Everything the host provides, type-erased once (C-2.8). Cheap to clone.
#[derive(Clone)]
pub struct Host {
    pub(crate) transport: Rc<dyn DynTransport>,
    pub(crate) store: Rc<dyn DynStore>,
    pub(crate) clock: Rc<dyn DynClock>,
    pub(crate) id_tokens: Option<Rc<dyn DynIdTokenSource>>,
    read_cancel: Rc<RefCell<Option<ReadCancel>>>,
    pub(crate) stream_window: usize,
    pub(crate) upload_policy: UploadPolicy,
    pub(crate) upload_preflight: Option<Rc<UploadPreflight>>,
    pub(crate) workers: Option<Rc<dyn crate::TransferWorkers>>,
}

impl core::fmt::Debug for Host {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Host")
            .field("id_tokens", &self.id_tokens.is_some())
            .finish_non_exhaustive()
    }
}

impl Host {
    /// Erases the host's implementations.
    pub fn new<T, S, C>(transport: T, store: S, clock: C) -> Host
    where
        T: Transport + 'static,
        S: LocalStore + 'static,
        C: Clock + 'static,
    {
        Host {
            transport: Rc::new(transport),
            store: Rc::new(store),
            clock: Rc::new(clock),
            id_tokens: None,
            read_cancel: Rc::default(),
            stream_window: 4,
            upload_policy: UploadPolicy::default(),
            upload_preflight: None,
            workers: None,
        }
    }

    /// Maximum in-flight groups for a stream. Each group is up to 8 MiB
    /// of ciphertext, plus transport buffers. Defaults to four groups,
    /// clamped to 1–8 for reads and measured uploads. This does not
    /// change the wire limits or require the network for a local write.
    pub fn with_stream_window(mut self, groups: usize) -> Self {
        self.stream_window = groups.clamp(1, 8);
        self
    }

    /// Install trusted platform workers for large transfers. The local
    /// serial implementation remains available if a worker is unavailable.
    pub fn with_transfer_workers(mut self, workers: impl crate::TransferWorkers + 'static) -> Self {
        self.workers = Some(Rc::new(workers));
        self
    }

    /// Set the early upload policy, including for explicit streaming creates.
    /// A transaction built with [`crate::Space::tx`] always waits for commit.
    pub fn with_upload_policy(mut self, policy: UploadPolicy) -> Self {
        self.upload_policy = policy;
        self
    }

    /// Ask the host before uploading a file or group of small files from
    /// the outbox. It receives the space and the number of new bytes,
    /// including manifests, after querying the server for existing chunks.
    /// It may reject the upload with a server problem, such as a quota
    /// refusal. A retry checks again. The check does not reserve any bytes.
    ///
    /// An importer with direct access to quota information can avoid
    /// starting a file it cannot finish. This defers early uploads even
    /// under [`UploadPolicy::Automatic`]. Ordinary clients need no callback.
    pub fn with_upload_preflight<F>(
        mut self,
        check: impl Fn(crate::SpaceId, u64) -> F + 'static,
    ) -> Self
    where
        F: Future<Output = Result<(), crate::Problem>> + 'static,
    {
        self.upload_preflight = Some(Rc::new(move |space, bytes| {
            check(space, bytes).boxed_local()
        }));
        self
    }

    /// Adds an ID token source (persons; machine accounts have none).
    pub fn with_id_tokens<I: IdTokenSource + 'static>(mut self, source: I) -> Host {
        self.id_tokens = Some(Rc::new(source));
        self
    }

    /// Let a preview interrupt its outstanding or subsequent chunk downloads,
    /// including tree page lookups, once `cancel` resolves. Only HTTP reads made
    /// by `work` through this host or its clones can return [`HostError::Cancelled`].
    /// Cache hits, session updates, writes and eviction run to completion.
    pub async fn with_cancellable_reads<T>(
        &self,
        cancel: impl Future<Output = ()> + 'static,
        work: impl Future<Output = T>,
    ) -> T {
        // The client polls local futures on one thread. Scope the signal to
        // each synchronous poll, restoring the enclosing value before yielding
        // (or unwinding) so concurrent downloads and sync never inherit it.
        struct Restore<'a>(&'a RefCell<Option<ReadCancel>>, Option<ReadCancel>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.replace(self.1.take());
            }
        }
        let signal = cancel.boxed_local().shared();
        futures::pin_mut!(work);
        poll_fn(|cx| {
            let previous = self.read_cancel.replace(Some(signal.clone()));
            let _restore = Restore(&self.read_cancel, previous);
            work.as_mut().poll(cx)
        })
        .await
    }

    pub(crate) fn read_cancel(&self) -> Option<ReadCancel> {
        self.read_cancel.borrow().clone()
    }

    /// A closed preview can interrupt a delay before its next HTTP read.
    pub(crate) async fn read_delay(&self, ms: u64) -> Result<(), HostError> {
        let wait = self.clock.sleep_ms(ms);
        if let Some(cancel) = self.read_cancel() {
            use futures::future::{Either, select};
            if let Either::Left(_) = select(cancel, wait).await {
                return Err(HostError::Cancelled);
            }
        } else {
            wait.await;
        }
        Ok(())
    }

    /// The clock's current time.
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }
}
