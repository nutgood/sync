//! Use the same account, space, version semantics and chunk workers as Drive.
//! Swift retrieves one random wrapping key from Keychain per local profile.
//! Protect KV values as well as the SDK's SECRETS rows. The blob store already
//! contains ciphertext. Do not touch its IDs or encryption format.
use fsync_client::{
    AutoComplete, BlobKind, BlobWrite, Host, HostError, HttpRequest, HttpResponse, IdTokenSource,
    LocalStore, StoreError, Sync, SyncConfig, TableId, Transport, TransportError, WriteBatch,
    WriteOp,
};
use fsync_client_native::{
    FileStore, NativeClock, ReqwestTransport, WsConnection, with_native_transfers,
};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    path::Path,
    pin::pin,
    rc::Rc,
    task::Poll,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

use crate::{Result, random};

pub const HOME: &str = "My drive";
pub const CLIENT: &str = "drive-web";
pub const NAMESPACE: &str = "org.fsync.drive";

struct Protected {
    store: FileStore,
    key: LessSafeKey,
}

fn damaged() -> StoreError {
    StoreError::Corrupt("Unable to unlock the Drive replica".into())
}

impl Protected {
    fn open(path: &Path, key: &[u8; 32]) -> Result<Self> {
        let store = FileStore::open(path).map_err(fsync_client::Error::from)?;
        let key = UnboundKey::new(&AES_256_GCM, key).expect("32-byte key");
        Ok(Self {
            store,
            key: LessSafeKey::new(key),
        })
    }
    fn aad(t: TableId, k: &[u8]) -> Aad<Vec<u8>> {
        Aad::from([b"drive-mac-kv-v1".as_slice(), &[t.0], k].concat())
    }
    fn seal(&self, mut batch: WriteBatch) -> std::result::Result<WriteBatch, StoreError> {
        for op in &mut batch.ops {
            if let WriteOp::Put { table, key, value } = op {
                let nonce =
                    random::<12>().map_err(|_| StoreError::Io("Nonce unavailable".into()))?;
                self.key
                    .seal_in_place_append_tag(
                        Nonce::assume_unique_for_key(nonce),
                        Self::aad(*table, key),
                        value,
                    )
                    .map_err(|_| damaged())?;
                value.extend_from_slice(&nonce);
            }
        }
        Ok(batch)
    }
    fn unseal(
        &self,
        t: TableId,
        k: &[u8],
        mut bytes: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, StoreError> {
        let n = bytes.len().checked_sub(12).ok_or_else(damaged)?;
        let nonce = Nonce::try_assume_unique_for_key(&bytes[n..]).map_err(|_| damaged())?;
        let size = self
            .key
            .open_in_place(nonce, Self::aad(t, k), &mut bytes[..n])
            .map_err(|_| damaged())?
            .len();
        bytes.truncate(size);
        Ok(bytes)
    }
}

impl LocalStore for Protected {
    async fn get(&self, t: TableId, k: &[u8]) -> std::result::Result<Option<Vec<u8>>, StoreError> {
        self.store
            .get(t, k)
            .await?
            .map(|v| self.unseal(t, k, v))
            .transpose()
    }
    async fn scan(
        &self,
        t: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> std::result::Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        self.store
            .scan(t, start, end, limit)
            .await?
            .into_iter()
            .map(|(k, v)| self.unseal(t, &k, v).map(|v| (k, v)))
            .collect()
    }
    async fn commit(&self, batch: WriteBatch) -> std::result::Result<(), StoreError> {
        self.store.commit(self.seal(batch)?).await
    }
    async fn commit_blobs(
        &self,
        kind: BlobKind,
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> std::result::Result<(), StoreError> {
        self.store
            .commit_blobs(kind, blobs, self.seal(batch)?)
            .await
    }
    async fn replace_cache(
        &self,
        evict: &[[u8; 32]],
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> std::result::Result<bool, StoreError> {
        self.store
            .replace_cache(evict, blobs, self.seal(batch)?)
            .await
    }
    async fn blob_get(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
    ) -> std::result::Result<Option<Vec<u8>>, StoreError> {
        self.store.blob_get(kind, id).await
    }
    async fn blob_put(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> std::result::Result<(), StoreError> {
        self.store.blob_put(kind, id, bytes).await
    }
    async fn blob_delete(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
    ) -> std::result::Result<(), StoreError> {
        self.store.blob_delete(kind, id).await
    }
    async fn blob_delete_many(
        &self,
        kind: BlobKind,
        ids: &[[u8; 32]],
    ) -> std::result::Result<(), StoreError> {
        self.store.blob_delete_many(kind, ids).await
    }
    async fn blob_list(&self, kind: BlobKind) -> std::result::Result<Vec<[u8; 32]>, StoreError> {
        self.store.blob_list(kind).await
    }
}

type Grant = (Zeroizing<String>, Instant);

#[derive(Default, Clone)]
pub struct Credentials {
    token: Rc<RefCell<Option<Grant>>>,
    pub requested: Rc<Cell<bool>>,
}
impl Credentials {
    pub fn set(&self, value: String, lifetime_ms: u64) {
        self.requested.set(false);
        self.token.replace(Some((
            Zeroizing::new(value),
            Instant::now() + Duration::from_millis(lifetime_ms.clamp(5000, 900000) - 5000),
        )));
    }
    fn valid(&self) -> Option<String> {
        let mut grant = self.token.borrow_mut();
        if let Some((value, expiry)) = grant.as_ref()
            && *expiry > Instant::now()
        {
            return Some(value.to_string());
        }
        *grant = None;
        None
    }
    pub fn take(&self) -> Option<Zeroizing<String>> {
        self.token.take().map(|(v, _)| v)
    }
}
impl IdTokenSource for Credentials {
    async fn id_token(&self, fresh: bool) -> std::result::Result<String, HostError> {
        if !fresh && let Some(value) = self.valid() {
            return Ok(value);
        }
        self.requested.set(true);
        Err(HostError::Cancelled)
    }
    async fn session_id_token(&self) -> std::result::Result<Option<String>, HostError> {
        Ok(self.valid())
    }
}

#[derive(Default, Clone)]
pub struct Network(Rc<Stats>);
#[derive(Default)]
struct Stats {
    sent: Cell<u64>,
    received: Cell<u64>,
    paused: Cell<bool>,
    pauses: Cell<u64>,
    wake: tokio::sync::Notify,
    #[cfg(test)]
    download: Cell<Option<Rc<ChunkGate>>>,
}

/// Hold one real response until the test sends a pause command.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ChunkGate {
    pub received: Cell<bool>,
    pub release: tokio::sync::Notify,
}

thread_local! {
    static PATIENT: Cell<bool> = const { Cell::new(false) };
}

/// Let the content reads of this future wait for sync to resume instead of
/// failing. Use it only to stream file bytes. The SDK holds no lock there.
pub async fn patient<T>(work: impl Future<Output = T>) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PATIENT.set(self.0);
        }
    }
    let mut work = pin!(work);
    poll_fn(|cx| {
        let _restore = Restore(PATIENT.replace(true));
        work.as_mut().poll(cx)
    })
    .await
}

impl Network {
    #[cfg(test)]
    pub(crate) fn hold_next_download(&self) -> Rc<ChunkGate> {
        let gate = Rc::new(ChunkGate::default());
        self.0.download.set(Some(gate.clone()));
        gate
    }

    pub fn totals(&self) -> (u64, u64) {
        (self.0.sent.get(), self.0.received.get())
    }
    pub fn pause(&self, on: bool) {
        if on && !self.0.paused.get() {
            self.0.pauses.set(self.0.pauses.get() + 1);
        }
        self.0.paused.set(on);
        if !on {
            self.0.wake.notify_waiters()
        }
    }
    /// Counts pauses, to tell whether one interrupted some work.
    pub fn pauses(&self) -> u64 {
        self.0.pauses.get()
    }
    pub async fn resumed(&self) {
        while self.0.paused.get() {
            self.0.wake.notified().await;
        }
    }
    /// Run again after a pause cut the work off. A failed copy source hides
    /// the offline error, so any failure counts. Never use this for a change
    /// that could have reached the outbox before it failed.
    pub async fn resumable<T>(
        &self,
        work: impl AsyncFn() -> std::result::Result<T, fsync_client::Error>,
    ) -> std::result::Result<T, fsync_client::Error> {
        loop {
            self.resumed().await;
            let pauses = self.pauses();
            match work().await {
                Err(_) if self.pauses() != pauses => {}
                result => return result,
            }
        }
    }
    // The SDK holds a space's lock across most requests. One that waits for
    // the user to resume would block every later command, including Resume.
    async fn admit(&self, content: bool) -> std::result::Result<(), TransportError> {
        while self.0.paused.get() {
            let mut wake = pin!(self.0.wake.notified());
            poll_fn(|cx| {
                if content && PATIENT.get() {
                    wake.as_mut().poll(cx).map(Ok)
                } else {
                    Poll::Ready(Err(TransportError::Unavailable("Sync is paused".into())))
                }
            })
            .await?;
        }
        Ok(())
    }
}
struct Metered {
    transport: ReqwestTransport,
    net: Network,
}
impl Transport for Metered {
    type Realtime = WsConnection;
    async fn http(&self, req: HttpRequest) -> std::result::Result<HttpResponse, TransportError> {
        let content = req.url.contains("/chunks/read");
        self.net.admit(content).await?;
        let size = req.body.len() as u64;
        let resp = self.transport.http(req).await?;
        let n = &*self.net.0;
        n.sent.set(n.sent.get().saturating_add(size));
        n.received
            .set(n.received.get().saturating_add(resp.body.len() as u64));
        #[cfg(test)]
        if content
            && PATIENT.get()
            && let Some(gate) = n.download.take()
        {
            gate.received.set(true);
            gate.release.notified().await;
        }
        Ok(resp)
    }
    async fn connect_realtime(
        &self,
        url: &str,
    ) -> std::result::Result<WsConnection, TransportError> {
        self.net.admit(false).await?;
        self.transport.connect_realtime(url).await
    }
}

pub async fn open(
    base: &Path,
    api: &str,
    label: &str,
    key: &[u8; 32],
    credentials: Credentials,
    net: Network,
) -> Result<Sync> {
    let mut cfg = SyncConfig::new(api, NAMESPACE, CLIENT, label);
    cfg.allow_http = api.starts_with("http://");
    cfg.policy.compact_pages = true;
    cfg.policy.mount_meta_prefix = Some("drive.star.".into());
    cfg.policy.auto_complete_invites = AutoComplete::Never;
    let store = Protected::open(&base.join("Replica"), key)?;
    let transport = Metered {
        transport: ReqwestTransport::new()?,
        net,
    };
    let host = Host::new(transport, store, NativeClock).with_id_tokens(credentials);
    Ok(Sync::open(cfg, with_native_transfers(host)).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn keychain_secret_and_row_identity_are_both_required() {
        let dir = tempfile::tempdir().unwrap();
        let t = TableId(2);
        let value = b"private local device material";
        let store = Protected::open(dir.path(), &[9; 32]).unwrap();
        let mut batch = WriteBatch::default();
        batch.put(t, b"a", value);
        store.commit(batch).await.unwrap();
        let raw = store.store.get(t, b"a").await.unwrap().unwrap();
        assert!(!raw.windows(value.len()).any(|s| s == value));
        assert!(store.unseal(t, b"b", raw).is_err());
        drop(store);
        let store = Protected::open(dir.path(), &[8; 32]).unwrap();
        assert!(store.get(t, b"a").await.is_err());
        drop(store);
        let store = Protected::open(dir.path(), &[9; 32]).unwrap();
        assert_eq!(store.get(t, b"a").await.unwrap().unwrap(), value);
        assert_eq!(store.scan(t, b"", None, 10).await.unwrap().len(), 1);
    }
}
