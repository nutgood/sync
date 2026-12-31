# Client core design: `fsync-client`, `fsync-client-native`, `fsync-e2e`

This document retains the initial design and its numbered implementation
amendments. Later notes take precedence over the sketches. C-3.11 and
[client-25](#implementation-note-client-25-current-sdk-and-replay-rules)
cover the current single-node SDK. See [API coverage](../api-coverage.md)
for links to the implemented signatures and runnable examples.

Where another area owns a definition (byte layout of a protocol structure, a KDF mapping,
a server rule) this document states the assumption in C-23 and uses it by name. Where no
other area owns it (local storage, client-only constructions, retry policy, the E2E plan),
this document fixes it exactly.

---

## C-0 Conventions

### C-0.1 Notation

- `||` concatenation. `u32be(x)`, `u64be(x)` big-endian fixed-width integers.
  `lp(x)` = `u32be(len(x)) || x` (used for every variable-length part in constructions
  defined here, so they are unambiguous whatever crypto.md does internally).
- `H(ctx; a, b, ...)` = `fsync_crypto::hash::hash(ctx, &[a, b, ...])`;
  `MAC(k, ctx; ...)` = `fsync_crypto::hash::mac(k, ctx, &[...])`;
  `KDF(k, ctx; ...)` = `fsync_crypto::hash::kdf(k, ctx, &[...])` (crypto.md C-26). The
  mapping of these three onto BLAKE3 hash / keyed / derive_key modes is crypto.md's; this
  document only fixes context strings and the ordered parts. Every part is concatenated in
  the listed order.
- `AEAD(k, nonce, pt, ad)` = XChaCha20-Poly1305 (`fsync_crypto::aead::seal`).
- `kem_wrap(pk, secret, Variant{..})` = `fsync_crypto::wrap::kem_wrap(&pk, &secret,
  &KemWrapAd::Variant{..})`; `sym_wrap(K, secret, Variant{..})` =
  `wrap::sym_wrap(&K, &secret, &SymWrapAd::Variant{..})` (crypto.md C-12.2/C-12.3, the only
  definition of wrap associated data; every symmetric wrap is a 73-byte `SymWrap`). The
  client never builds wrap AD bytes itself.
- Secret key types (`SpaceEpochKey`, `SpaceTagKey`, `DedupKey`, `FileKey`, `ChunkKey`,
  `KeySeed`, `MasterKey`, `LinkSecret`, `InviteSecret`, ...) come only from
  `fsync_crypto::secret`.
- Hex, B64 (base64url, no padding) and Time as in API Conventions.
- IDs: `SpaceId [16]`, `AccountId [32]`, `DeviceId [16]`, `NodeId [16]`, `InviteId [16]`,
  `KeyId [32]`, `ChunkId [32]`, `ManifestId [32]`, `VersionId [32]`, `MemberId [32]`,
  `MountKeyId [32]`, `BatchId [32]`, `Head [32]`. All are newtypes from
  `fsync_proto::ids` only (the prolly and tree crates re-export them). `key_id` is the
  encoding.md E-4 stable ID (hash of the generation-0 public key), `device_id` is derived
  from the device's keys (E-4), `link_id`/`mount_key_id` as in E-4; all are computed with
  the `ids::` functions.

### C-0.2 Context strings introduced by this document

All are `const`s in `fsync_crypto::ctx` (convention of architecture.md); crypto.md MUST
list them. Safety numbers, the invite secret and share links use crypto.md's strings
(crypto.md C-19, C-20, C-22); the client defines no string for them.

| String | Const | Section |
| --- | --- | --- |
| `fsync pairing code v1` | `PAIRING_CODE` | C-6.5 |
| `fsync local record v1` | `LOCAL_RECORD` | C-19.3 |

### C-0.3 Client constants

| Constant | Value | Section |
| --- | --- | --- |
| `HTTP_TIMEOUT` | 60 s per request (long-poll requests: `wait + 15 s`) | C-2.2 |
| `LONG_POLL_WAIT` | 25 s (`wait=25`) | C-15.4 |
| `RT_PING_INTERVAL` / `RT_DEAD_AFTER` | 30 s / 90 s | C-15.2 |
| `BACKOFF_BASE` / `BACKOFF_CAP` | 500 ms / 60 s, jitter factor in [0.5, 1.0) | C-17.2 |
| `SESSION_REFRESH_MARGIN` | refresh when `now >= expires_at - min(5 min, lifetime/5)` | C-7.3 |
| `ENROLLMENT_POLL` | 2 s | C-18.2 |
| `HAVE_SLICE` | `min(5000, limits.edge_slice)` IDs per `chunks/have` | C-10.2 |
| `UPLOAD_REQUEST_MAX` | 32 MiB of chunk ciphertext per `PUT .../chunks` (always at least one chunk) | C-10.2 |
| `STALE_KEYRING_RETRIES` | 5 consecutive, then backoff | C-17 |
| `HEAD_CONFLICT_RETRIES` | 3, then take a lease (admins) | C-17 |
| `INVITE_TTL` | 7 days | C-13 |
| `NEW_ACCOUNT_WARNING` | 30 days | C-13.4 |
| `CHECKPOINT_EVERY_BATCHES` / `CHECKPOINT_EVERY` | 1000 / 24 h (both configurable, spec 6.7) | C-12.1 |
| `CHECKPOINT_JITTER` | uniform 0–30 s before starting | C-12.1 |
| `SPACE_LIST_REFRESH` | 5 min, and on `NOTIFY space_added` | C-15.1 |
| `BATCH_LOG_RETENTION` | keep verified log records after the current base checkpoint (table `batch_log`) | C-12.4 |

---

## C-1 Crates, dependencies, build

### C-1.1 `fsync-client` (portable)

```toml
[dependencies]
fsync-crypto.workspace = true
fsync-proto.workspace = true
fsync-chunk.workspace = true
fsync-prolly.workspace = true
fsync-tree.workspace = true
fsync-document.workspace = true
futures = { workspace = true }          # 0.3.34, default-features = false, features = ["std", "async-await"]
serde.workspace = true                  # 1.0.230
serde_json.workspace = true
thiserror.workspace = true
hex.workspace = true
zeroize.workspace = true

[target.'cfg(target_arch = "wasm32")'.dependencies]
getrandom = { workspace = true, features = ["wasm_js"] }

[target.'cfg(target_arch = "wasm32")'.dev-dependencies]
wasm-bindgen-test = { workspace = true }   # 0.3.80

[features]
test-hooks = []    # C-2.12; enabled only by fsync-e2e
```

- No direct dependency on `blake3`, `ciborium`, `ml-*`, `p384`, `chacha20poly1305`: all crypto
  goes through `fsync-crypto`, all CBOR through `fsync-proto` (one deterministic codec).
- No `url` crate: URLs are built by string concatenation from the discovery document (C-7.2).
- Probed (Dec 2026, rustc 1.100.1): this dependency set plus the crypto set builds for
  `wasm32-unknown-unknown` and native; `wasm-bindgen-test 0.3.80` runs under node 24 with
  `wasm-bindgen-cli 0.2.130` (the wasm-bindgen version it locks), `getrandom` `wasm_js` works
  in node.

### C-1.2 `fsync-client-native` (native only)

```toml
[dependencies]
fsync-client.workspace = true
fsync-proto.workspace = true
fsync-crypto.workspace = true
reqwest = { workspace = true }            # 0.13.5, default-features = false, features = ["rustls", "http2"]
tokio = { workspace = true }              # 1.54.2, features = ["rt", "macros", "time", "sync", "net"]
tokio-tungstenite = { workspace = true }  # 0.30.0, default-features = false, features = ["connect", "rustls-tls-webpki-roots"]
futures-util = { workspace = true }       # 0.3.34, default-features = false, features = ["sink", "std"]
thiserror.workspace = true
hex.workspace = true
```

Probed: builds and runs on Linux; the only rustls crypto provider pulled in is `aws-lc-rs`
(reqwest `rustls` feature and tokio-tungstenite agree), so no process-level provider
conflict. `File::try_lock` (std, stable) is used for the store lock; no extra crate.

### C-1.3 `fsync-e2e` (native only, tests)

```toml
[dependencies]
fsync-client = { workspace = true, features = ["test-hooks"] }
fsync-client-native.workspace = true
fsync-server.workspace = true
fsync-proto.workspace = true
fsync-crypto.workspace = true
tokio = { workspace = true, features = ["rt", "macros", "time", "sync", "net"] }
tempfile = "3.27.0"
futures = { workspace = true }
serde_json.workspace = true
```

### C-1.4 Additions to root `[workspace.dependencies]`

```toml
futures = { version = "0.3.34", default-features = false, features = ["std", "async-await"] }
futures-util = { version = "0.3.34", default-features = false, features = ["sink", "std"] }
reqwest = { version = "0.13.5", default-features = false, features = ["rustls", "http2"] }
tokio = { version = "1.54.2", features = ["rt", "macros", "time", "sync", "net"] }
tokio-tungstenite = { version = "0.30.0", default-features = false, features = ["connect", "rustls-tls-webpki-roots"] }
wasm-bindgen-test = "0.3.80"
tempfile = "3.27.0"
fsync-e2e = { path = "crates/fsync-e2e" }
```

(`tokio` may already be added by server.md with more features; features are additive.)

### C-1.5 Lints

- `#![forbid(unsafe_code)]`, clippy `-D warnings`.
- `fsync-client` sets `#![allow(async_fn_in_trait)]` at crate root. Reason: rustc warns on
  `async fn` in public traits because callers cannot add `Send` bounds; not requiring `Send`
  is the point (architecture.md, wasm is single-threaded). Probed: without the allow, the
  warning fails `-D warnings`.

### C-1.6 Commands

```
cargo build --target wasm32-unknown-unknown -p fsync-client
CARGO_TARGET_DIR=target/fsync-client cargo test -p fsync-client
# wasm smoke test (C-21); runner = wasm-bindgen-cli of the exact wasm-bindgen version in Cargo.lock
cargo install wasm-bindgen-cli --version 0.2.130
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  cargo test -p fsync-client --target wasm32-unknown-unknown --release
CARGO_TARGET_DIR=target/fsync-e2e cargo test -p fsync-e2e
# mobile type checks without the NDK or Xcode (crypto.md Implementation note crypto-3);
# release builds use the default BLAKE3 backend with the platform toolchain
cargo check -p fsync-client --target aarch64-linux-android --features fsync-crypto/blake3-pure
cargo check -p fsync-client --target aarch64-apple-ios --features fsync-crypto/blake3-pure
```

The release smoke test above targets the client alone. Use
`./drive.sh test-wasm` to run the client, document, SQLite, Prolly and
tree tests together. The SQL adapter also needs Clang and LLVM for the
bundled SQLite build. The launcher selects the wasm-bindgen version pinned
in Cargo.lock.

---

## C-2 Host interface

### C-2.1 Async model

1. Every I/O trait uses native `async fn` in traits. No `Send` or `Sync` bound anywhere in
   the portable crates. The client handle is `!Send` (it holds `Rc`).
2. The core never spawns tasks and never blocks. It exposes futures; the host polls them.
   Background work is one future, `Sync::run()` (C-3.1), which the host spawns once on a
   single-threaded executor. Inside it, concurrency is `futures::future::select` /
   `futures::stream::FuturesUnordered` over the core's own futures.
3. Timers come only from `Clock::sleep_ms` (C-2.5). Wake-ups between core futures use
   `futures::channel::mpsc::unbounded` and `futures::channel::oneshot`.
4. Shared state is `Rc<...>`. Synchronous state uses `RefCell` and a borrow is never held
   across an `.await` (enforced by review; clippy `await_holding_refcell_ref` is on by
   default as warn and therefore denied). State that must be held across awaits uses
   `futures::lock::Mutex` (C-2.11).

### C-2.2 HTTP transport

```rust
pub enum Method { Get, Post, Put, Delete }

pub struct HttpRequest {
    pub method: Method,
    pub url: String,                      // absolute
    pub headers: Vec<(String, String)>,   // in order; names lowercase
    pub body: Vec<u8>,
    pub timeout_ms: u64,
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,   // names lowercased by the transport
    pub body: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("network unavailable: {0}")] Unavailable(String),   // connect failure, DNS, offline
    #[error("timed out")]                Timeout,
    #[error("connection broken: {0}")]  Broken(String),          // reset mid-request: outcome unknown
    #[error("not supported")]            Unsupported,             // e.g. no realtime on this host
}

pub trait Transport {
    /// One HTTP exchange. Any HTTP status is Ok(response); only transport failures are Err.
    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError>;

    type Realtime: RealtimeConnection + 'static;
    /// Opens a WebSocket to `url` (ws:// or wss://) with subprotocol `fsync.v1`.
    /// Hosts without realtime return Err(Unsupported); the core then long-polls (C-15.4).
    async fn connect_realtime(&self, url: &str) -> Result<Self::Realtime, TransportError>;
}
```

- Transports MUST NOT follow redirects for anything but `GET` and MUST surface `307` to
  the core (API Storage: hosted-profile `307` on reads is followed by the core with a plain
  unauthenticated `GET`; single-node never sends it).
- `Unavailable` and `Timeout` before any byte was sent are "definitely not delivered";
  `Broken` and `Timeout` after sending are "outcome unknown". The core treats every
  transport error as outcome unknown (C-17.1), which is always safe.

### C-2.3 Realtime connection

```rust
pub trait RealtimeConnection {
    /// Sends one binary WebSocket message. Concurrent with recv().
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError>;
    /// Next binary message; Ok(None) when the peer closed. Text messages are an error (Broken).
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError>;
    /// Idempotent; pending recv() resolves Ok(None).
    async fn close(&self);
}
```

Both methods take `&self` so that the core can await `recv()` in one future while another
future sends. Implementations keep the two halves behind separate async mutexes.

### C-2.4 Local store

The local replica is an ordered key-value store with atomic multi-key commits, plus a blob
area for chunk-sized values. The store is schema-agnostic: tables are numbers; the client
core owns the schema (C-5).

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TableId(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlobKind {
    Cache = 1,    // downloaded chunks; evictable
    Pending = 2,  // encrypted chunks not yet uploaded; never evicted by the store
    Page = 3,     // locally built Prolly pages; owned by the tree integration (C-11.1)
    Pinned = 4,   // selected file containers and tree pages, outside ordinary cache eviction
}

pub enum WriteOp {
    Put { table: TableId, key: Vec<u8>, value: Vec<u8> },
    Delete { table: TableId, key: Vec<u8> },
    /// Deletes keys k with start <= k < end in `table`.
    DeleteRange { table: TableId, start: Vec<u8>, end: Vec<u8> },
}

#[derive(Default)]
pub struct WriteBatch { pub ops: Vec<WriteOp> }

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("io: {0}")] Io(String),
    #[error("corrupt: {0}")] Corrupt(String),
    #[error("locked by another process")] Locked,
}

pub trait LocalStore {
    async fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    /// Ascending by key bytes; keys k with start <= k < end (end None = to the end of table).
    async fn scan(&self, table: TableId, start: &[u8], end: Option<&[u8]>, limit: usize)
        -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError>;
    /// Atomic and durable when it returns Ok: after a crash either all ops are visible or none.
    /// Ops apply in order. Reads issued after commit() returns see the new values.
    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError>;

    /// Durable when it returns Ok. Overwriting an existing id with the same bytes is a no-op.
    async fn blob_put(&self, kind: BlobKind, id: &[u8; 32], bytes: &[u8]) -> Result<(), StoreError>;
    async fn blob_get(&self, kind: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError>;
    async fn blob_delete(&self, kind: BlobKind, id: &[u8; 32]) -> Result<(), StoreError>;
    async fn blob_list(&self, kind: BlobKind) -> Result<Vec<[u8; 32]>, StoreError>;
}
```

- Blobs and KV are not atomic together. Rule: write blobs first, then commit the KV rows
  that reference them; delete KV references first, then blobs. Orphan blobs are collected
  at open (C-5.5).
- The core ships `MemoryStore` (BTreeMap + HashMap, `RefCell`), used by unit tests, the
  wasm smoke test and hosts without persistence.
- The store holds device and account private keys (C-5.1 table `secrets`). Hosts SHOULD
  place it in app-private storage; `FileStore` creates files with mode 0600 on unix.

### C-2.5 Clock

```rust
pub trait Clock {
    /// Milliseconds since the Unix epoch, UTC. May jump; the core never assumes monotonicity
    /// for correctness, only for scheduling.
    fn now_unix_ms(&self) -> u64;
    async fn sleep_ms(&self, ms: u64);
}
```

The core never calls `SystemTime::now()`. Request timestamps (C-7.2), invite expiries,
checkpoint cadence and backoff all use this clock.

### C-2.6 ID tokens

OIDC sign-in (authorization code + PKCE, spec 14.2) needs a browser and is host work.

```rust
pub trait IdTokenSource {
    /// Returns a currently valid ID token for the person. `fresh = true` after the server
    /// answered `signin_required`: the host MUST run a new interactive sign-in.
    async fn id_token(&self, fresh: bool) -> Result<String, HostError>;
    async fn session_id_token(&self) -> Result<Option<String>, HostError> {
        self.id_token(false).await.map(Some)
    }
}
```

[Machine accounts](../machines.md) use a separate host without an
`IdTokenSource`. The owner's authenticated session registers the machine.
Its own sessions prove possession of its device key and omit `id_token`.

### C-2.7 Randomness

All randomness comes from `fsync_crypto::rng::{fill, random32, u32}` (getrandom 0.4; on
wasm32 the `wasm_js` backend, configured in the crate's target dependencies). The core does
not take an RNG parameter. A getrandom failure surfaces as `Error::Rng` and aborts the
operation without side effects. Deterministic test vectors are generated in the crypto,
chunk and proto crates from explicit seeds, not through the client.

### C-2.8 Type erasure and `Host`

`async fn` traits are not dyn-compatible. The core erases them once, at construction:

```rust
pub(crate) type LocalBoxFuture<'a, T> = futures::future::LocalBoxFuture<'a, T>;

pub(crate) trait DynTransport {
    fn http<'a>(&'a self, req: HttpRequest) -> LocalBoxFuture<'a, Result<HttpResponse, TransportError>>;
    fn connect_realtime<'a>(&'a self, url: &'a str)
        -> LocalBoxFuture<'a, Result<Box<dyn DynRealtime>, TransportError>>;
}
impl<T: Transport> DynTransport for T { /* Box::pin(T::http(self, req)), boxes T::Realtime */ }
// likewise DynRealtime, DynStore, DynClock, DynIdTokenSource

pub struct Host {
    pub(crate) transport: Rc<dyn DynTransport>,
    pub(crate) store: Rc<dyn DynStore>,
    pub(crate) clock: Rc<dyn DynClock>,
    pub(crate) id_tokens: Option<Rc<dyn DynIdTokenSource>>,
}
impl Host {
    pub fn new<T, S, C>(transport: T, store: S, clock: C) -> Host
    where T: Transport + 'static, S: LocalStore + 'static, C: Clock + 'static;
    pub fn with_id_tokens<I: IdTokenSource + 'static>(self, source: I) -> Host;
}
```

`Sync`, `Space` and `Node` hide host types. Rust applications can also use
generic helpers such as `Registered<S, R>` for a custom reducer and state.

### C-2.9 Driving on native

- Tests and single-threaded apps: a tokio `current_thread` runtime and a
  `tokio::task::LocalSet`; `local.spawn_local(sync.run())`, then await API futures inside
  `local.run_until(...)`. Probed with reqwest and tokio-tungstenite futures inside a
  `LocalSet`.
- Multi-threaded apps: `fsync_client_native::NativeHandle` (C-19.5) owns one OS thread
  running a `current_thread` runtime + `LocalSet` with the `Sync`; other threads send it
  closures over a channel. The handle is `Send + Sync + Clone`.

### C-2.10 Driving on Wasm

The [Drive worker](../../../drive/src/worker.ts) starts the session's
`run` future through [wasm-bindgen](../../../crates/fsync-web/src/drive.rs).
The [browser host](../../../crates/fsync-web/src/host.rs) delegates HTTP,
WebSocket, timing, file and replica operations to browser primitives. It uses
typed arrays for binary data. The [store](../../../drive/src/store.ts)
encrypts the device replica in IndexedDB. Link viewers and demo services
use separate in-memory replicas. See [Drive](../drive.md) for key lifetime,
single-writer ownership and the online sign-in requirement.

### C-2.11 Concurrency inside the core

- `Inner` holds: `Host`, config, the discovery document, `RefCell<AccountStatus>`,
  `futures::lock::Mutex<()> account_lock`, and `RefCell<HashMap<SpaceId, Rc<SpaceCell>>>`.
- `SpaceCell` holds `futures::lock::Mutex<SpaceState>`. Every operation that reads and
  then writes a space's verified state, outbox head or keyring (verification, signing,
  keyring appends) holds that space's mutex for its whole duration.
- Lock order: `account_lock` before any space lock; several space locks in ascending
  `SpaceId` byte order (membership changes over mounted descendants, promotion). Network
  I/O while holding a space lock is allowed (single-threaded; it only serialises that space).
- API reads (`read`, `list`, `meta.get`) do not take the space mutex; they read the last
  committed provisional layer (`Rc<TreeView>`, replaced atomically after each commit).

### C-2.12 Test hooks (`feature = "test-hooks"`)

Tamper tests corrupt server responses in a wrapping `Transport` (C-20.2), so the core needs
almost nothing. The feature adds only:

- `Sync::debug_state(space) -> DebugSpaceState` (verified seq/head, keyring n/hash, base_seq,
  device_seq, outbox length) for assertions.
- `Space::debug_sign_batch_without_sending(ops) -> Vec<u8>`: builds and signs the next
  batch (consuming a device_seq locally) but does not enqueue it; used to obtain genuinely
  signed batches that a "malicious server" later replays (C-20.3).
- `Space::debug_sign_batch_with_epoch(ops, epoch) -> Vec<u8>`: the same, with every op
  sealed under the given (older, held) epoch instead of `e*` (C-20.4 T-19).
- `Sync::debug_device_secret_keys()`: device signing key bytes, for injecting keyring entries
  signed by a legitimate non-admin (C-20.4 T-08).
- `Sync::debug_build_acceptance(invite_id, space_id, mac: Option<[u8; 32]>) -> Vec<u8>`: a
  genuinely signed `Acceptance` that is not posted (C-20.3 E-14).
- `Space::debug_checkpoint_with_state_hash(fake: [u8; 32])`: runs C-12.2 with a wrong
  `state_hash` (C-20.3 E-21).
- `Space::debug_put_with_edges(path, bytes, edges: Vec<ChunkId>)`: registers and commits a
  version whose edge list and `edges_hash` differ from the manifest's (C-20.4 T-15).
- `testing::RawRealtime`: the frame codec and handshake of `api/realtime.rs` over a
  `Transport`, sending and receiving arbitrary messages (C-20.3 E-15).

None of these exist without the feature.

---

## C-3 Public API

All handles are cheap `Clone` (`Rc` inside), `!Send`. All async methods return
`Result<_, Error>` (C-3.10). Types not shown are plain owned structs.

### C-3.1 Opening

```rust
pub struct SyncConfig {
    /// Origin of the instance, e.g. "https://sync.example.org". Discovery is fetched from
    /// `{instance}/.well-known/fsync.json`.
    pub instance: String,
    pub namespace: String,          // reverse-DNS, spec 14.3; the app's namespace
    pub client_id: String,          // OAuth client ID, sent at enrollment
    pub device_label: String,
    pub allow_http: bool,           // permit http:// instance (tests only); default false
    pub policy: SyncPolicy,
}

pub struct SyncPolicy {
    pub checkpoint_every_batches: u64,     // default 1000
    pub checkpoint_every_ms: u64,          // default 86_400_000
    pub auto_complete_invites: AutoComplete, // default VerifiedOnly (C-13.4)
    pub follow: Follow,                    // default Namespace (spaces in config.namespace)
    pub use_realtime: bool,                // default true; false = long-poll (C-15.4)
}

pub struct Sync { inner: Rc<Inner> }

impl Sync {
    /// Opens the local replica, fetches discovery if not cached (or older than 24 h),
    /// restores identity if present. Never requires network if identity and discovery exist.
    pub async fn open(config: SyncConfig, host: Host) -> Result<Sync, Error>;
    /// Background loop: session upkeep, realtime/long-poll sync, outbox flushing, checkpoints,
    /// invite completion, maintenance. Returns only on shutdown() or a fatal store error.
    /// A full store (StoreError::QuotaExceeded) is not fatal. The commit is retried once after
    /// evicting cache. If that fails, the loop sets Status::storage_full and retries with backoff.
    pub fn run(&self) -> futures::future::LocalBoxFuture<'static, Result<(), Error>>;
    pub fn shutdown(&self);
    /// Drives sync and the outbox until every followed space is caught up with the server
    /// position read at call time and the outbox is empty or blocked. For tests and for hosts
    /// that do not poll run(). Safe to call while run() is polled.
    pub async fn flush(&self) -> Result<(), Error>;
    pub fn account_status(&self) -> AccountStatus;
}

/// Named `AccountStatus` so that it never collides with proto's `chain::AccountState`
/// (the chain verification state machine, C-6.3).
pub enum AccountStatus {
    NoAccount,
    MasterKeyUnconfirmed { account_id: AccountId },   // C-6.8; space operations refused
    PendingEnrollment { enrollment_id: String, code: String, fingerprint: String },
    Ready { account_id: AccountId, device_id: DeviceId },
    Reset { effective_at_ms: u64 },                   // a reset is pending (GET /v1/me)
}
```

### C-3.2 Account onboarding

```rust
impl Sync {
    /// First sign-in (C-18.1). Builds keys and chain entry 0 and calls POST /v1/accounts.
    pub async fn sign_up(&self) -> Result<SignUpOutcome, Error>;
    pub fn master_key_ceremony(&self) -> Option<MasterKeyCeremony>;
    /// Checks the re-entered groups; on success wipes the local copy of the master key.
    pub async fn confirm_master_key(&self, answers: &[(u8, String)]) -> Result<(), Error>;

    /// Second device asks to be enrolled by an existing one (C-18.2).
    pub async fn request_enrollment(&self, want: KeyChoice) -> Result<PendingEnrollment, Error>;
    /// Show the returned code, or continue if the device already has approval.
    pub async fn request_primary_access(&self) -> Result<Option<PendingEnrollment>, Error>;
    /// Polls GET /v1/enrollments/{id} until approved/declined/expired, then finishes.
    pub async fn await_enrollment(&self) -> Result<EnrollmentOutcome, Error>;
    /// Enrolls with a key of its own and no approval (C-18.3).
    pub async fn self_enroll(&self, account_id: AccountId) -> Result<(), Error>;
    /// Recovery with the master key text (C-18.4). Returns the other devices for removal.
    pub async fn recover(&self, master_key: &str) -> Result<Recovery, Error>;
}

pub enum SignUpOutcome {
    Created { account_id: AccountId },              // ceremony pending
    AccountExists { account_id: Option<AccountId> } // identity already bound (C-22 SI-13)
}
pub struct MasterKeyCeremony {
    pub text: String,             // "FSMK1-XXXX-...", 15 groups (spec 4.6)
    pub qr_payload: Vec<u8>,      // the 37 raw bytes; host renders the QR code
    pub ask_groups: [u8; 2],      // 1-based group indices to re-enter, chosen at random, distinct
}
pub enum KeyChoice { Primary, Own }
pub struct PendingEnrollment { pub enrollment_id: String, pub code: String, pub fingerprint: String, pub expires_at_ms: u64 }
pub enum EnrollmentOutcome { Approved { key: KeyChoice }, Declined, Expired }
pub struct Recovery { pub other_devices: Vec<DeviceInfo>, pub unrecoverable: Vec<KeyId> }
impl Recovery {
    /// Removes the chosen devices (default: all others), rotates every key they held,
    /// issues a new master key (spec 4.6 MUSTs) and returns the new ceremony.
    pub async fn complete(self, sync: &Sync, remove: Vec<DeviceId>) -> Result<MasterKeyCeremony, Error>;
}
```

### C-3.3 Devices

```rust
impl Sync { pub fn devices(&self) -> Devices; }
impl Devices {
    pub async fn list(&self) -> Result<Vec<DeviceInfo>, Error>;                 // from own chain
    pub async fn pending(&self) -> Result<Vec<EnrollmentRequest>, Error>;       // GET /v1/enrollments
    /// spec 13.3 pair(): approve a request after the person compared code and fingerprint.
    pub async fn approve(&self, enrollment_id: &str, key: KeyChoice) -> Result<(), Error>;
    pub async fn decline(&self, enrollment_id: &str) -> Result<(), Error>;      // DELETE
    /// spec 13.3 revoke(): remove-device + rotate keys + account-key entries + epoch rotation (C-14.4).
    pub async fn revoke(&self, device: DeviceId) -> Result<RevokeOutcome, Error>;
}
pub struct RevokeOutcome {
    pub unrotated: Vec<KeyId>,                       // still pending for this removal
    pub without_holder: Vec<KeyId>,                   // subset with no direct holder
    pub unrecoverable: Vec<KeyId>,                   // app keys without a usable recovery copy
    pub incomplete_spaces: Vec<SpaceId>,             // pending keyring updates
}
pub struct EnrollmentRequest {
    pub enrollment_id: String, pub code: String,
    pub fingerprint: String,          // C-6.5, computed locally from the listed keys
    pub requested_key: KeyChoice,
    pub preselect: KeyChoice,         // spec 4.2 preselection rule (C-18.2 step 6)
    pub device_label: Option<String>, pub client_id: String, pub namespace: String,
}
pub struct DeviceInfo { pub device_id: DeviceId, pub label: String, pub client_id: String,
    pub enrolled_at_n: u32, pub keys: Vec<KeyId>, pub this_device: bool,
    pub recovery_unavailable: bool }
```

### C-3.4 Recovery, master key, reset

```rust
impl Sync { pub fn recovery(&self) -> RecoveryApi; }
impl RecoveryApi {
    /// spec 13.3 recovery.export(): issue a new master key (master-key entry + PUT master-blob).
    pub async fn replace_master_key(&self) -> Result<MasterKeyCeremony, Error>;
    pub async fn start_reset(&self) -> Result<ResetInfo, Error>;   // POST /v1/me/reset (ID token)
    pub async fn cancel_reset(&self) -> Result<(), Error>;         // DELETE /v1/me/reset
}
```

### C-3.5 Spaces

```rust
impl Sync {
    /// Finds this account's root space in config.namespace named `name` (C-11.4), creating it
    /// if none exists.
    pub async fn space(&self, name: &str) -> Result<Space, Error>;
    pub async fn create_space(&self, name: &str) -> Result<Space, Error>;   // always new
    pub async fn space_by_id(&self, id: SpaceId) -> Result<Space, Error>;
    pub async fn spaces(&self) -> Result<Vec<SpaceInfo>, Error>;            // GET /v1/spaces
}
impl Space {
    pub fn id(&self) -> SpaceId;
    pub async fn info(&self) -> Result<SpaceInfo, Error>;
    pub async fn put(&self, path: &str, data: PutSource, opts: PutOptions) -> Result<Node, Error>;
    pub async fn node(&self, path: &str) -> Result<Option<Node>, Error>;
    pub async fn node_by_id(&self, id: NodeId) -> Result<Option<Node>, Error>;
    pub async fn list(&self, path: &str) -> Result<Vec<DirEntry>, Error>;
    pub async fn mkdir(&self, path: &str) -> Result<Node, Error>;           // creates parents
    pub fn tx(&self) -> Tx;
    pub async fn share(&self, path: &str, opts: ShareOptions) -> Result<Invitation, Error>;
    pub async fn members(&self) -> Result<Vec<Member>, Error>;
    pub async fn remove_member(&self, account: AccountId) -> Result<(), Error>;
    pub async fn invites(&self) -> Result<Vec<InviteAdminView>, Error>;     // GET .../invites
    pub async fn complete_invite(&self, invite: InviteId, confirm: bool) -> Result<(), Error>;
    pub async fn resend_invite(&self, invite: InviteId) -> Result<(), Error>;
    pub async fn cancel_invite(&self, invite: InviteId) -> Result<(), Error>;
    pub async fn checkpoint_now(&self) -> Result<CheckpointInfo, Error>;
    pub async fn checkpoints(&self) -> Result<Vec<CheckpointInfo>, Error>;  // GET .../checkpoints
    pub async fn usage(&self) -> Result<SpaceUsage, Error>;                 // GET .../usage
    pub async fn delete(&self) -> Result<(), Error>;                        // DELETE /v1/spaces/{id}
    pub async fn pending(&self) -> Result<Vec<PendingWrite>, Error>;        // outbox view
    pub async fn cancel_pending(&self, intent: u64) -> Result<(), Error>;   // C-16.5
    pub fn status(&self) -> SpaceStatus;
}
pub enum PutSource { Bytes(Vec<u8>), Reader(Box<dyn ByteSource>) }
pub trait ByteSource { fn read<'a>(&'a mut self, buf: &'a mut [u8]) -> LocalBoxFuture<'a, Result<usize, HostError>>; }
pub struct PutOptions { pub meta: Vec<(String, MetaValue)>, pub media_type: Option<String>, pub mtime_ms: Option<u64> }
pub struct DirEntry { pub node_id: NodeId, pub name: String, pub kind: NodeKind, pub deleted: bool }
pub struct SpaceInfo { pub space_id: SpaceId, pub namespace: String, pub name: Option<String>,
    pub owner: AccountId, pub parent: Option<SpaceId>, pub role: Role, pub checkpointer: bool,
    pub seq: u64, pub keyring_n: u32, pub fault: Option<TamperReport> }
```

```rust
/// Metadata field value. Encoded as one deterministic CBOR data item (proto codec) and stored
/// as the bytes of a `meta` op field (the tree crate treats values as opaque bytes, PT-7.5):
/// Bool → CBOR bool, Int → CBOR int, Text → tstr, Bytes → bstr, List → array of these.
/// Decoding rejects anything else (the field reads as absent and a `FaultyOp` is not raised:
/// the op itself applied).
pub enum MetaValue { Bool(bool), Int(i64), Text(String), Bytes(Vec<u8>), List(Vec<MetaValue>) }
```

The raw metadata API omits floating point values because encoding.md E-2.2
forbids CBOR floats and the proto decoder
rejects them. Applications that need floats store them as `Bytes` (e.g. 8-byte IEEE 754
big-endian).

### C-3.6 Nodes

```rust
impl Node {
    pub fn id(&self) -> NodeId;
    pub async fn path(&self) -> Result<Option<String>, Error>;  // None if unreachable/deleted
    pub fn meta(&self) -> Meta;
    pub fn read(&self, range: Option<(u64, u64)>) -> ReadStream;   // [start, end) in plaintext bytes
    pub async fn read_all(&self) -> Result<Vec<u8>, Error>;
    pub async fn versions(&self) -> Result<Vec<VersionInfo>, Error>;   // known DAG, newest first
    pub async fn at(&self, v: VersionId) -> Result<VersionView, Error>;
    pub async fn restore(&self, v: VersionId) -> Result<VersionId, Error>;
    pub async fn conflicts(&self) -> Result<Vec<VersionInfo>, Error>;  // heads; [0] is the winner
    pub async fn resolve(&self, keep: VersionId) -> Result<VersionId, Error>; // merge of all heads
    pub async fn write(&self, data: PutSource, opts: PutOptions) -> Result<VersionId, Error>;
    pub async fn rename(&self, new_name: &str) -> Result<(), Error>;
    pub async fn move_to(&self, new_parent_path: &str) -> Result<(), Error>;
    pub async fn delete(&self) -> Result<(), Error>;          // tombstone (spec 8.3) + tree delete
    pub async fn undelete(&self) -> Result<(), Error>;        // tree restore + version with parent = tombstone
    pub async fn share_link(&self, rights: LinkRights) -> Result<ShareLink, Error>;   // C-14.6
}
impl Meta {
    pub async fn get(&self, field: &str) -> Result<Option<MetaValue>, Error>;
    pub async fn all(&self) -> Result<Vec<(String, MetaValue)>, Error>;
    pub async fn set(&self, field: &str, value: MetaValue) -> Result<(), Error>;
    pub async fn remove(&self, field: &str) -> Result<(), Error>;
}
pub struct ReadStream { /* ... */ }
impl ReadStream { pub async fn next(&mut self) -> Option<Result<Vec<u8>, Error>>; }
pub struct VersionInfo { pub id: VersionId, pub parents: Vec<VersionId>,
    pub seq: Option<u64>,   // None = local, not yet committed
    pub author: AccountId, pub device: DeviceId, pub kind: VersionKind, pub is_head: bool }
pub enum VersionKind { Content { size: u64, media_type: String, name: String, mtime_ms: u64 },
    Tombstone, Moved { to: SpaceId } }
pub struct VersionView { /* read(range), read_all(), info */ }
```

Field names starting with `fsync.` are reserved for the client (C-11.4); `Meta::set` rejects
them with `Error::InvalidArgument`.

### C-3.7 Transactions

```rust
impl Tx {
    pub async fn put(&mut self, path: &str, data: PutSource, opts: PutOptions) -> Result<Node, Error>;
    pub async fn mkdir(&mut self, path: &str) -> Result<Node, Error>;
    pub fn meta_set(&mut self, node: NodeId, field: &str, value: MetaValue);
    pub fn meta_remove(&mut self, node: NodeId, field: &str);
    pub async fn rename(&mut self, node: NodeId, new_name: &str) -> Result<(), Error>;
    pub async fn move_to(&mut self, node: NodeId, new_parent_path: &str) -> Result<(), Error>;
    pub async fn delete(&mut self, node: NodeId) -> Result<(), Error>;
    /// Validates the size bound, then enqueues exactly one intent (one batch, spec 13.2).
    pub async fn commit(self) -> Result<(), Error>;
}
```

Inside a `Tx`, path resolution sees the tx's own earlier operations (C-11.2). Dropping a `Tx`
without `commit` discards it; its `Pending` blobs are collected at next open (C-5.5).
`commit` fails with `Error::TxTooLarge` if the batch would exceed `limits.max_batch_bytes`
(computed with the worst-case encoded size of every op and a 4 KiB margin for the signature
and header; C-9.5).

### C-3.8 Sharing

```rust
pub struct ShareOptions {
    pub to_email: String,
    pub role: Role,                    // Reader | Writer | Admin
    pub with_history: bool,
    pub delivery: Delivery,            // Instance (POST .../send) | SelfDelivered (secret, C-13.2)
    pub expires_in_ms: Option<u64>,    // default 7 days
}
pub struct Invitation { pub invite_id: InviteId, pub space_id: SpaceId,
    pub link: String /* with fragment when SelfDelivered */ }

impl Sync {
    pub async fn invitations(&self) -> Result<Vec<MyInvite>, Error>;            // GET /v1/me/invites
    pub async fn inspect_invite(&self, link: &str) -> Result<InvitePublic, Error>; // GET /v1/invites/{id}
    pub async fn accept_invite(&self, link_or_id: &str, key: Option<KeyId>) -> Result<SpaceId, Error>;
    /// Opens a share link (C-14.6) without an account; read-only.
    pub async fn open_link(config: SyncConfig, host: Host, link: &str) -> Result<LinkSpace, Error>;
}
pub enum LinkRights { Read }           // the PoC supports read-only links (C-22 SI-16)
pub struct ShareLink { pub url: String, pub space_id: SpaceId }
```

`Space::share(path)`: if `path` is the space root, the invitation is on this space. Otherwise
the node is first promoted to its own space (C-14.2) and the invitation is on the new space.

### C-3.9 Status, events, usage

```rust
impl Sync {
    pub fn status(&self) -> Status;
    pub fn events(&self) -> EventStream;                 // each call gets its own receiver
    pub async fn usage(&self) -> Result<Usage, Error>;   // GET /v1/me/usage
    pub async fn namespace_info(&self, ns: &str) -> Result<NamespaceInfo, Error>;
    pub async fn me(&self) -> Result<Me, Error>;         // GET /v1/me
    pub async fn sign_out(&self) -> Result<(), Error>;   // DELETE /v1/sessions/current
}
pub struct Status { pub online: bool, pub realtime: bool, pub pending_batches: u64,
    pub pending_bytes: u64, pub blocked: Vec<(SpaceId, u64, ErrorCode)>, pub faulted: Vec<SpaceId>,
    pub update_required: BTreeSet<SpaceId>, pub waiting_for_memory: BTreeSet<SpaceId>,
    pub document_errors: BTreeSet<SpaceId>, pub history_incomplete: BTreeSet<SpaceId>,
    pub storage_full: bool }
impl EventStream { pub async fn next(&mut self) -> Option<Event>; }
pub enum Event {
    SpaceUpdated { space: SpaceId, seq: u64 },
    SpaceAdded { space: SpaceId },
    Tamper { space: Option<SpaceId>, report: TamperReport },
    FaultyOp { space: SpaceId, seq: u64, index: u32, reason: String },
    FaultyWriter { space: SpaceId, version: VersionId },      // edges_hash mismatch (spec 5.3)
    Conflict { space: SpaceId, node: NodeId },
    WriteBlocked { space: SpaceId, intent: u64, code: ErrorCode },
    WriteCommitted { space: SpaceId, intent: u64, seq: u64 },
    InviteReceived { invite: InviteId },
    InviteAwaitingConfirmation { space: SpaceId, invite: InviteId, warning: Option<NewAccountWarning> },
    EnrollmentRequested { enrollment_id: String },
    CheckpointObjection { space: SpaceId, keyring_n: u32 },
    ResetStarted { effective_at_ms: u64 },
    MasterBlobFetched,                                        // NOTIFY master_blob_fetched
    StatusChanged(Status),
}
```

### C-3.10 Errors

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("offline")] Offline,
    #[error("tampering detected: {0:?}")] Tamper(TamperReport),
    #[error("server: {code:?}")] Server { code: ErrorCode, problem: Box<Problem> },
    #[error("not found")] NotFound,
    #[error("quota exceeded")] QuotaExceeded,
    #[error("transaction exceeds the batch limit")] TxTooLarge,
    #[error("no key for this space or epoch")] KeyUnavailable,
    #[error("saving this offline copy was cancelled")] PinCancelled,
    #[error("This device needs more memory to open the document. Close other apps and try again.")] DocumentMemory,
    #[error("Sync could not read a document on this device. Keep your local data and try again.")] DocumentEngine,
    #[error("Update Sync before opening this space. Keep your local data.")] UnsupportedEngine,
    #[error("version content no longer retained")] VersionGone,
    #[error("faulty writer: {0}")] FaultyWriter(String),
    #[error("master key not confirmed")] MasterKeyNotConfirmed,
    #[error("not signed in")] NoAccount,
    #[error("invalid argument: {0}")] InvalidArgument(String),
    #[error("space is faulted")] SpaceFaulted(SpaceId),
    #[error("store: {0}")] Store(#[from] StoreError),
    #[error("host: {0}")] Host(HostError),
    #[error("randomness unavailable")] Rng,
    #[error("protocol: {0}")] Protocol(String),   // undecodable server response that is not tamper
}

// If a document exceeds this device's memory budget, flush returns
// DocumentMemory and lists the space in waiting_for_memory. If the
// engine itself fails, flush returns DocumentEngine and lists the space
// in document_errors. The worker keeps the previous verified state,
// syncs other spaces and tries again after a minute. Catching up clears
// a replay warning. A local edit that stopped before signing keeps its
// warning until it can proceed or is discarded. Unfollowing clears both.
//
// history_incomplete lists spaces that could not be replayed because
// this device lacks a record, key or object or cannot read it (C-12.5).
// They keep syncing, but the device cannot check or write checkpoints.
//
// storage_full is set only by run(), after a commit failed even with the
// cache evicted. A pass that stores everything clears it. Nothing from the
// failed commit was applied, and queued writes stay in the outbox.
pub struct TamperReport {
    pub space: Option<SpaceId>, pub account: Option<AccountId>,
    pub check: TamperCheck, pub seq: Option<u64>, pub keyring_n: Option<u32>, pub detail: String,
}
pub enum TamperCheck {
    HeadChain,            // spec 6.5 step 1
    MerkleRoot, BatchSignature, DeviceNotValid,          // step 2
    RoleAtKeyring,        // step 3
    EpochAtKeyring,       // step 3a: an op's epoch is not the newest epoch at keyring_len
    KeyringAnchor,        // step 4
    DeviceSeq,            // step 5
    SeenHead,             // step 6
    NotExtending,         // log view does not extend pinned (seq, head) (spec 6.5)
    LogRollback,          // server position below pinned seq
    KeyringChain, KeyringSignature, KeyringAuthority, KeyringRollback, KeyringFork, KeyringRule,
    ChainChain, ChainSignature, ChainAuthority, ChainRollback, ChainFork,
    NonCanonical,         // re-encoding differs from received bytes, or any other encoding.md
                          // L1 rule fails in a served batch or entry (C-9.2 step 1, C-8.2)
    WrongSpace,           // space_id mismatch (replay)
    DeviceSeqCollision,   // our own device_seq used by a batch we did not sign
    ServerResponse,       // e.g. POST /v1/spaces returned a space_id we did not compute
}
```

`ErrorCode` and `Problem` are `fsync_proto` types (API Errors).

### C-3.11 Mapping of §13 to Rust

| Spec | Rust | Notes |
| --- | --- | --- |
| `Sync.open({account, dataDir})` | `Sync::open(SyncConfig, Host)` | `dataDir` is the host's `FileStore` path |
| `sync.space("music")` | `Sync::space("music")` | C-11.4 |
| `music.put(path, file, {meta})` | `Space::put(path, PutSource, PutOptions{meta})` | one batch |
| `t.meta.set(k, v)` | `Node::meta().set(k, v)` | `meta` op |
| `t.read({range})` | `Node::read(Some((a, b)))` | `ReadStream` |
| `t.versions()` | `Node::versions()` | |
| `t.at(v)` | `Node::at(v)` | |
| `t.restore(v)` | `Node::restore(v)` | |
| `t.conflicts()` | `Node::conflicts()` | winner first |
| `music.tx(fn)` | `Space::tx()` … `Tx::commit()` | FFI-friendly builder instead of a closure |
| `drive.share(path, {to, rights, withHistory})` | `Space::share(path, ShareOptions)` | `to` is an email (spec 7.4: never an account ID) |
| `t.shareLink({rights})` | `Node::share_link(LinkRights::Read)` | read-only, SI-16 |
| `sync.status.subscribe` | `Sync::status()`, `Sync::events()` | |
| `sync.devices.pair()` | new device: `request_enrollment`/`await_enrollment`; old: `devices().approve` | |
| `sync.devices.revoke(id)` | `devices().revoke(id)` | |
| `sync.recovery.export()` | `recovery().replace_master_key()` | C-22 SI-17 |
| `defineView`, `view` | `Space::define_view`, `Space::view`, `View::query`, `subscribe`, `publish` | [Local and published views](../views.md) |
| `doc`, editing and named versions | `Space::doc`, `Document::read`, `edit`, `edit_at`, `tag`, `at_tag`, `restore` | [Loro 1.x profile](../documents.md) |
| Presence and provisional updates | `Space::set_presence`, `presence`, `send_live_ops`, `live_ops` | [Live messages](../live.md) require WebSocket |
| `pin` | `Space::pin`, `Node::pin`, `Sync::pins`, `refresh_pins` | [Device-local selections](../offline.md) |
| Optional typed metadata | `Space::define_metadata`, `Node::typed_meta` | [Application schemas](../typed-metadata.md) leave raw metadata available |
| `registerType` | `Space::register_type`, `Space::stream` | [Versioned event streams](../streams.md) and local deterministic reducers |
| `space.log` | `Space::log`, `Log::append`, `read`, `open` | Signed batches above the local checkpoint floor |
| `blobs.*` | `Space::blobs().put`, `get`, `get_by_id`, `list` | Immutable encrypted objects addressed by manifest ID |
| Crypto and key primitives | [`fsync-crypto`](../../../crates/fsync-crypto/src/lib.rs) | Public primitives for alternative clients |
| Machine accounts (§7.9) | `Sync::prepare_machine`, `Machines::register`, `Node::delegate_machine`, `Space::delegate_machine`, `Machines::revoke` | [Scope, expiry and namespace policy](../machines.md) |

---

## C-4 Internal modules

```
crates/fsync-client/src/
  lib.rs              re-exports; Sync, Space, Node, Tx, Meta handles (thin)
  host.rs             C-2 traits, Dyn* erasure, Host
  config.rs           SyncConfig, SyncPolicy, C-0.3 constants
  error.rs            Error, TamperReport, TamperCheck
  store/mod.rs        C-5 table ids, key encoders, record types, Txn helper (builds WriteBatch)
  store/memory.rs     MemoryStore
  api/mod.rs          typed calls for the 40 endpoints, auth headers, Problem parsing, 307, wrong_region
  api/realtime.rs     frame codec (Message = [type, id, body]), handshake, request ids
  account/mod.rs      AccountStatus, own identity, key holdings
  account/chain.rs    fetch + verify (proto chain::AccountState) + pin; device validity (C-6.7)
  account/build.rs    building/signing chain entries of every kind
  account/onboard.rs  sign-up, enrollment, self-enroll, approval, recovery, reset, master key
  session.rs          C-7
  keyring/mod.rs      fetch + verify + pin, KeyringState wrapper, deferred anchor checks
  keyring/keys.rs     epoch key unwrapping (C-8.4), KeyCache
  keyring/build.rs    entry builders, KeyringAppend assembly (C-8.6)
  log/verify.rs       C-9.2
  log/apply.rs        C-9.3 op dispatch
  log/build.rs        C-9.5 batch building and signing
  objects/put.rs      C-10.1 local part of put
  objects/upload.rs   C-10.2 have/reserve/put/edges
  objects/read.rs     C-10.4
  objects/cache.rs    C-10.6
  tree.rs             C-11 PageStore impl, verified tree, overlay, paths, mounts
  versions.rs         version DAG, heads, conflicts, restore/resolve builders
  checkpoint.rs       C-12
  invites.rs          C-13
  membership.rs       C-14 share/promotion/removal/rotation/links
  sync_loop.rs        C-15
  outbox.rs           C-16
  events.rs           Event fan-out, Status
  wasm_tests.rs       C-21 (cfg(all(test, target_arch = "wasm32")))
```

Each module is unit-testable against `MemoryStore` and a scripted `Transport`
(`api::testing::ScriptedTransport`: a queue of expected requests and canned responses).

---

## C-5 Local store schema

The schema is private to `fsync-client` but fixed here so that modules written in
parallel agree, and so that a `FileStore` written by one build opens in another.

### C-5.1 Tables

Keys are raw bytes; integers in keys are big-endian so that byte order equals numeric
order. Values are deterministic CBOR (`fsync_proto::cbor`) of the record named, unless
stated as raw bytes.

| Id | Name | Key | Value |
| --- | --- | --- | --- |
| 1 | `meta` | UTF-8 name | per name, see C-5.2 |
| 2 | `secrets` | UTF-8 name, or name `\0` binary suffix | `SecretRecord` (C-5.2) |
| 3 | `chain` | `account_id[32] \|\| u32be(n)` | raw `ChainEntry` bytes as received |
| 4 | `chain_pin` | `account_id[32]` | `ChainPin` |
| 5 | `space` | `space_id[16]` | `SpaceRecord` |
| 6 | `keyring` | `space_id[16] \|\| u32be(n)` | raw `KeyringEntry` bytes as received |
| 7 | `log_head` | `space_id[16] \|\| u64be(seq)` | raw 32 B head |
| 8 | `dev_seq` | `space_id[16] \|\| device_id[16]` | `u64be` last verified `device_seq` |
| 9 | `epoch_key` | `space_id[16] \|\| u32be(epoch)` | raw 32 B `SEK_e` |
| 10 | `version` | `space_id[16] \|\| node_id[16] \|\| u64be(seq) \|\| u32be(op_index)` | `VersionRecord` |
| 11 | `version_idx` | `space_id[16] \|\| version_id[32]` | `node_id[16] \|\| u64be(seq) \|\| u32be(op_index)` |
| 12 | `outbox` | `space_id[16] \|\| u64be(intent_id)` | `Intent` (C-16.1) |
| 13 | `batch_log` | `space_id[16] \|\| u64be(seq)` | raw `LogRecord` bytes, kept for seq after the base checkpoint (C-12.4) |
| 14 | `invite_secret` | `space_id[16] \|\| invite_id[16]` | raw 32 B link secret `I` (C-13.2); inviter's device only, to show the link again |
| 15 | `space_name` | UTF-8 namespace `\|\| 0x00 \|\|` UTF-8 name | `space_id[16]` |
| 16 | `anchor_check` | `space_id[16] \|\| u64be(log_seq) \|\| u32be(n)` | raw 32 B `log_head` to compare (C-8.2) |
| 17 | `own_batch` | `space_id[16] \|\| u64be(device_seq)` | `OwnBatch` |
| 18 | `pending_obj` | `space_id[16] \|\| manifest_id[32]` | `UploadJob` (C-10.2) |
| 19 | `tree_overlay` | `space_id[16] \|\|` tree key bytes (PT-5.1) | CBOR `[value: bstr / null]` (null = deleted since the base) |
| 20 | `break_duty` | `space_id[16] \|\| u32be(epoch)` | `BreakDuty` (C-5.3 item 5, C-14.1): rewrap and post-break checkpoint obligations of a history break signed by this device |
| 24 | `document` | space and node IDs | Verified document image and digest |
| 25 | `document_peer` | space, node and device IDs | Locally reserved peer ID and next counter |
| 26 | `document_draft` | outbox key | Recovery content and edit base retained through acknowledgement or conflict |
| 27 | `live_counter` | space and device IDs | Last sent or accepted counter, big-endian `u64` |
| 28 | `document_archive` | space, node and typed suffix | Private earlier image, label or promotion mapping |
| 32 | `offline_pin` | space and node IDs | Last complete index for a direct offline selection |

Local pending version records (not yet committed) use `seq = u64::MAX` in table 10 keys
and are rewritten under their real seq when the batch is verified.

### C-5.2 Records (CDDL; all maps use these exact text keys)

```cddl
; table meta
"schema"    => uint                       ; = 1
"instance"  => { origin: tstr, doc: bstr, fetched_ms: uint }   ; doc = InstanceDocument JSON bytes
"identity"  => { account_id: bstr .size 32, device_id: bstr .size 16, email: tstr / null,
                 state: "unconfirmed" / "ready" / "pending-enrollment" }
"enrollment"=> { enrollment_id: tstr, code: tstr, account_id: bstr .size 32 / null, want: "own" / "primary" }
"next_intent" => uint
"document-rules\0" || space_id[16] => { seq: uint, base: bstr .size 32 / null, rules: uint }  ; C-12.5

; table secrets
SecretRecord = { kind: "device" / "account-key" / "master-pending" / "master-replacement" /
                       "session" / "pending-signup",
                 data: bstr }             ; data = crypto crate's serialized secret (zeroized after use)
; names: "device" (DKem+DSig secret keys), "master-pending" (FSMK1 text until confirmed),
;        "master-replacement" ({master, replaces}, Implementation note client-26),
;        "session" ({token, key, expires_ms}), "pending-signup" (C-18.1 step 7),
;        "akey\0" || key_id[32] || u32be(generation)  (account key private halves)

ChainPin = { n: uint, hash: bstr .size 32 }

SpaceRecord = {
  namespace:   tstr,
  owner:       bstr .size 32,
  parent:      bstr .size 16 / null,
  keyring_n:   int,                 ; last verified index; -1 = nothing verified yet
  keyring_hash: bstr .size 32,
  seq:         uint,                ; last verified seq; 0 = empty
  head:        bstr .size 32,       ; head at seq (zeros at 0)
  base_seq:    uint,                ; lowest seq whose head is known (0 when verified from genesis)
  device_seq:  uint,                ; last device_seq this device signed in this space
  tree_base:   { cp_id: bstr .size 32, seq: uint, epoch: uint } / null,
                                    ; base CheckpointRoot (C-12.3); null = initial tree (PT-5.4)
  tree_last:   [uint, uint] / null, ; OpPos of the last op applied to the verified tree
  last_ckpt:   { keyring_n: uint, seq: uint, at_ms: uint } / null,
  api:         tstr / null,         ; wrong_region override (C-17)
  followed:    bool,
  fault:       bstr / null,         ; CBOR TamperReport; non-null = space faulted (C-9.4)
  objections:  [* uint],            ; keyring_n of checkpoints this client objected to
}

VersionRecord = {
  version_id: bstr .size 32,
  node_id:    bstr .size 16,
  parents:    [* bstr .size 32],
  kind:       "content" / "tombstone" / "moved",
  manifest_id: bstr .size 32 / null,
  edges_hash: bstr .size 32 / null,
  fk:         bstr .size 32 / null,   ; plaintext file key (local replica is trusted)
  name: tstr, mtime_ms: uint, size: uint, media_type: tstr,
  moved_to:   bstr .size 16 / null,
  author:     bstr .size 32,
  device:     bstr .size 16,
  seq:        uint,                   ; u64::MAX while local
}

OwnBatch = { batch_id: bstr .size 32, intent_id: uint }   ; proto Batch::id() (encoding.md E-10.3)

BreakDuty = {                         ; table 20, key (space_id, epoch e of the HistoryBridge)
  anchor_seq: uint,                   ; the epoch entry's log_seq
  state:      "rewrap" / "checkpoint",
                                      ; rewrap: intents not yet written (verified log < anchor_seq)
                                      ; checkpoint: intents written; checkpoint once they are verified
  intents:    [* uint],               ; outbox intent ids of the rewrap intents (empty in "rewrap")
}
```

Every record here, and every other map the client decodes (`MetaValue`, realtime frames,
cached tree payloads), goes through proto's codec (encoding.md E-16.1): fixed text keys with
`MapDecoder::{req, opt}`, integer keys with `MapDecoder::{req_int, opt_int}`, and maps with
dynamic keys (e.g. `PolicyBody.min_engine`, `MetaBody.set`, `KeyringAppend.expect`) with
`Decoder::map_entries()`, which rejects out-of-order or duplicate keys by encoded-byte order.
The client has no ad hoc map decoder.

### C-5.3 What commits together

One `WriteBatch` each, so a crash never leaves a half-applied state:

1. Verifying keyring entries `n..m`: their `keyring` rows, `SpaceRecord.keyring_n/hash`,
   new `epoch_key` rows, new `anchor_check` rows, removal of satisfied `anchor_check` rows,
   and the `break_duty` changes of item 5 (a new duty for every verified `epoch` entry
   carrying a `HistoryBridge` signed by this device; deletion of a duty satisfied by a
   verified checkpoint entry).
2. Verifying one or more consecutive batches `seq..seq'`: `log_head` rows, `dev_seq` rows,
   `version`/`version_idx` rows, `batch_log` rows, changed `tree_overlay` rows,
   `SpaceRecord.{seq, head, tree_last}`, deletion of committed `outbox` intents and
   `own_batch` rows that
   matched (C-9.4), `pending_obj` cleanup, and the `break_duty` changes of item 5 (rewrap
   intents written when the verified log reaches a duty's `anchor_seq`). Tree pages are
   written as blobs before.
3. Signing a batch: `outbox` intent update (`signed`), `own_batch` row,
   `SpaceRecord.device_seq`.
4. Pinning a chain: `chain` rows and `chain_pin`.
5. **History-break obligations** (spec 4.4 "the granting client MUST append rewrap ops";
   prolly-tree.md PT-8.8 post-break checkpoint; C-14.1). The commit of item 1 that verifies
   an `epoch` entry `e` of space `S` whose `history` is a `HistoryBridge` and which this
   device signed also writes `break_duty[S, e]`. If the verified log is already at the
   entry's `log_seq` (the usual case: the entry was anchored at this device's verified
   head), the same commit writes the `rewrap` intents for `S` (C-14.1) into `outbox` and
   the duty with `state = "checkpoint"` and their ids; otherwise the duty is written with
   `state = "rewrap"`, and the item-2 commit that verifies the log up to `anchor_seq`
   writes the intents and moves it to `"checkpoint"`. When none of a `"checkpoint"` duty's
   intents remain in `outbox` (all verified), the client writes a checkpoint of `S`
   ignoring the cadence (C-12.2); the item-1 commit that verifies any checkpoint entry of
   `S` whose epoch is `>= e` deletes the duty. On open (C-3.1) and after every verified
   commit, pending duties are resumed from their recorded state, so a crash between the
   keyring commit and verification never drops the obligation. A duty is deleted without
   action when this device can no longer write in `S` (removed member, faulted or deleted
   space); a checkpoint duty that this device cannot perform (no checkpoint role any more)
   is likewise dropped and logged.

### C-5.4 Versioning

`meta."schema" = 1`. On open, an unknown higher value fails with `StoreError::Corrupt`.
Migrations are added as numbered sections here.

### C-5.5 Blob collection at open and on idle

- `Pending` blobs not referenced by any `pending_obj.chunks` are deleted.
- `Page` blobs are deleted once a checkpoint they belong to has been superseded by a newer
  verified base and the server holds them. See client-8 for the base retention
  rule and client-23 for returning devices.
- `Pinned` blobs have a separate budget, 1 GiB by default. The pin manager
  tracks overlapping selections, reconciles incomplete indexes at startup
  and releases unreferenced copies. Reads try protected copies before the
  ordinary cache. Verified document images use table 24 and can survive
  removal of the selection for later log verification.
- `Cache` blobs are evicted LRU beyond `cache_limit_bytes` (config, default 1 GiB); the
  access order is kept in memory only (eviction after restart is by `blob_list` order).

---

## C-6 Account

### C-6.1 Local identity

A device holds: `device_id`, DKem and DSig key pairs (secrets `"device"`), the private
halves of every account key generation granted to it (`"akey\0"…`), its own pinned chain.

The single device key type is crypto's `fsync_crypto::device::DeviceKeys {kem, sig}`
(crypto.md C-26); the client defines none. `DeviceKeys::generate() -> Result<([u8; 16],
DeviceKeys), CryptoError>` creates fresh seeds and returns the derived ID, which the client
wraps in proto's `DeviceId` (`DeviceId(id)`). The derivation is encoding.md E-4's
(`H("fsync device id v1" || u32le(len(dsig)) || dsig || dkem)[0..16]`), so the result
equals `fsync_proto::ids::device_id(dsig, dkem)` (crypto.md C-26 cross-crate test). The
device ID is never random: verifiers recompute it from the keys in the chain entry that
introduces the device (E-4, L1), and the server rejects a mismatching enrollment (server.md
S-10.3.5). Secret `"device"` stores the two 32-byte seeds (crypto.md C-5.5); on load the
client calls `DeviceKeys::from_seeds` and recomputes the ID with `DeviceKeys::device_id()`.

### C-6.2 Chain fetch, verification, pinning (spec 4.2, TOFU)

For any account `A` (own, collaborator, invitee):

1. `pin = chain_pin[A]` (absent = never seen).
2. Request `GET /v1/accounts/{A}/chain` with `after = pin.n - 1` if `pin.n >= 1`, no
   `after` if `pin` is absent or `pin.n = 0` (then the response starts at entry 0).
3. If `pin` exists: the first returned entry MUST have index `pin.n` and hash `pin.hash`
   (else `ChainFork`); an empty response means the server claims a shorter chain
   (`ChainRollback`).
4. Feed entries in order to `fsync_proto::chain::AccountState::apply(entry_bytes)`
   (encoding.md E-21), resumed from the stored entries (rows in table 3) or from its
   snapshot encoding. For entry 0 the state machine checks
   `account_id == H(ACCOUNT_ID; entry0)` (proto's `ChainEntry::account_id()`); a mismatch
   is `ChainChain`.
5. Commit new rows and the new pin (C-5.3 item 4) before using anything from them.
6. Pinning is TOFU: the first chain seen for `A` is trusted; afterwards only extensions are
   accepted. The account ID itself always authenticates entry 0.

Chains of others are fetched lazily: when a signature by one of `A`'s devices must be
verified (C-6.7), when completing an invitation (C-13.4), and when wrapping to `A`'s key.

### C-6.3 Derived account state

From proto's `chain::AccountState` (encoding.md E-21, C-23.2): devices (`device_id →
{dkem_public, dsig_public, label, client_id, enrolled_n, removed_n}`), account keys
(`key_id → generations [{generation, public, holders, wrapped_to_primary}]`, recoverable
flag, label; `key_id` stable across generations, E-4), which key is primary, current
`master_public` and `master_kem_public`, machine accounts. The client opens grants
addressed to its `device_id` with DKem. A current primary holder can also open the
current `wrapped_to_primary` of a recoverable app key. In each case it checks the
derived public key against the verified chain before it stores the key. An app copy
gives the primary holder read access only. Signatures, checkpoints, key rotation and
changes to the space require a holder grant. A key kept apart has no recovery copy.

### C-6.4 Building chain entries

Every entry: `account_id` (zeros only in entry 0), `n = pin.n + 1`, `prev = pin.hash`,
`kind`, `body` (encoding.md CDDL), `signer` (this `device_id`, or `"master"`), `suite = 1`,
`sig = key.sign(ChainEntry::SIG_CTX, &[&entry.signed_body()])` (or proto's
`ChainEntry::sign(&key)` builder, which does exactly this; `key` is the device DSig or the
master signing pair). crypto's `sign` prepends the context itself, so proto's
`signing_input()` (`ctx || signed_body`, test vectors only, encoding.md E-3.2) is never passed
to crypto. Submit with
`POST /v1/accounts/{account_id}/chain`. On `chain_conflict`: refetch (C-6.2), rebuild the
entry against the new head (re-check that the operation still makes sense, e.g. the device
to remove is still enrolled), retry; at most 5 times.

Key wraps inside bodies use crypto.md's typed AD (C-0.1), all over the 32-byte key seed:

- `KeyGrant`/`HolderGrant`/`GrantKeyBody.wrapped_private`: `kem_wrap(device.dkem_public,
  seed, AccountKeyToDevice{account_id, key_id, generation, device_id})`.
- `wrapped_to_primary` and `RecoveryWrap.wrapped`: `kem_wrap(primary_public(pg), seed,
  AccountKeyToPrimary{account_id, key_id, generation, primary_generation: pg})`, `pg` the
  primary key's generation the wrap targets.
- Master blob: C-14.4 step 3, C-18.1 step 5 (`AccountKeyToMaster`).

### C-6.5 Pairing fingerprint

Shown on both devices during approval so that the person can check that the request the
old device sees carries the new device's keys (the server-chosen `code` only identifies the
request; C-22 SI-14).

```
fp = H(PAIRING_CODE; device_id[16], lp(dkem_public), lp(dsig_public))
display = crockford32(fp[0..5])  as "XXXX-XXXX"
```

`crockford32`: the 40 bits of `fp[0..5]` taken most significant first in 5-bit groups,
each mapped through the alphabet `0123456789ABCDEFGHJKMNPQRSTVWXYZ`. `dkem_public` and
`dsig_public` are the exact bytes sent in `EnrollmentCreateRequest` (after B64 decoding).

### C-6.6 Safety number

As crypto.md C-22 (`fsync_crypto::ids::safety_number(a, b)`: 60 digits for the pair of
accounts, 12 groups of 5). Used when completing an instance-delivered invitation (C-13.4)
and offered for any member (`Space::members()` carries it).

### C-6.7 Device validity (used for keyring entries and batches)

Given an account `A`, a `device_id` `D` and a keyring prefix length `k` (the verifier's view),
let `L = L(A, k)`: the `chain_len` of the newest entry among keyring entries `0..k-1` that
is either a `member` add or change record for `A` (`MemberRecord.chain_len`) or an
`account-key` entry for `A` (`AccountKeyBody.chain_len`); 0 if there is none. The same
definition is in encoding.md E-6.2 and is answered by proto's `KeyringState` at prefix `k`
(`min_chain_len(member, k)`, C-8.3). The `MemberRecord`s in `GenesisBody.members` count as
add records (they are the initial membership; C-23.2 asks encoding.md E-6.2 to say so).

1. Make sure the pinned chain of `A` has at least `L` entries; fetch if not (C-6.2). If the
   server cannot supply them, the check fails with `KeyringRule` ("chain shorter than the
   keyring requires") and the space stops (it is withholding data referenced by signed state).
   This is tamper, never an honest admin's mistake: the server rejects at commit any
   `chain_len` longer than the subject's chain (server.md S-9.3.1, encoding.md E-6.2/E-6.4
   account-key reference rule; C-8.2).
2. Find `D`'s enrollment in the chain (fetch more if not found in the pinned entries; if the
   current chain has no such device the check fails: `DeviceNotValid`).
3. If `D` was removed at chain index `r`: valid iff `r >= L` (spec 6.5 step 2: "not removed
   before the account's minimum chain length recorded in the keyring"; C-22 SI-23).
4. Valid → verify the signature with `D`'s `dsig_public`.

This rule depends only on the keyring prefix and the (append-only, pinned) chain, so every
client reaches the same decision (spec 6.8 determinism).

### C-6.8 Master key ceremony (spec 4.6)

- `MasterKey::generate()`, `to_display_string()`; text `FSMK1-` + 15 groups (crypto.md
  C-18.1 owns the format and checksum). From `M` the client uses crypto.md's
  `signing_key_pair()` (`master_public`) and the master KEM pair
  `KemKeyPair::from_seed(KDF(M, "fsync master kem seed v1", ""))` (`master_kem_public`,
  crypto.md C-18.3). The text is kept in secret `"master-pending"` until confirmed, so a crash
  between account creation and confirmation can show it again.
- `ask_groups`: two distinct 1-based group indices in 1..=15 chosen uniformly at random.
  `confirm_master_key` compares each answer to the group after normalising: uppercase,
  `O → 0`, `I`/`L → 1`, strip spaces and `-`. Success deletes `"master-pending"` and sets
  `identity.state = "ready"`. Failure returns `InvalidArgument` (unlimited retries).
- While `state = "unconfirmed"` every space operation returns `MasterKeyNotConfirmed`.

---

## C-7 Session

### C-7.1 Opening (spec 14.2, API Sessions)

1. `client_nonce = rng::random32()`.
2. `POST /v1/sessions` `{id_token?, account_id: hex, device_id: hex, client_nonce: b64}`.
   Use `IdTokenSource::session_id_token()` for a normal open. By default this supplies
   `id_token(false)`. A host with an expired login token can return `None` to try a
   new device proof within the server’s last-sign-in window. The sign-in deadline
   stays fixed until the server accepts another ID token.
3. `ss = dkem.decapsulate(&kem_ciphertext)`;
   `session_key = fsync_crypto::session::session_key(&ss, &account_id, &device_id,
   &client_nonce, &server_nonce)` (crypto.md C-17.2).
4. `sig = session::sign_session(&dsig, &SessionTranscript{api, account_id, device_id,
   kem_ciphertext, client_nonce, server_nonce})` (crypto.md C-17.1), where `api` is the
   discovery `api` string byte for byte.
5. `POST /v1/sessions/{session_id}/prove {sig}` → `{session_token, expires_at}`.
   Must be sent within 60 s of step 2; if step 3–4 took longer, restart at 1.
6. Store `{token, key, expires_ms}` in secret `"session"`.

`signin_required` at step 2 → `id_token(true)` and retry once. `unauthorized` at step 2
→ the device may not be current: re-read own chain with the ID token. If the signed chain
shows that this device was removed, or the answer has kind `account_reset` (C-18.11), wipe
secrets and go to `NoAccount`. Any other answer, `not_found` included, proves neither: emit
`DeviceVerificationRequired` and keep all secrets.

### C-7.2 Authenticated requests

- URL: `api.trim_end_matches('/') + path_and_query`, where `api` is the discovery value or
  the space's `wrong_region` override.
- Headers, in this order: `authorization: FSync <token>`, `fsync-timestamp: <unix
  seconds, decimal>`, `fsync-mac: <B64 of 32-byte MAC>`, `content-type` when there is a
  body (`application/json`, `application/cbor`, or `application/cbor-seq`),
  `idempotency-key` for creating POSTs (C-17.3).
- MAC: `session_key.request_mac(method, path_and_query, &session::body_hash(body),
  timestamp)` (crypto.md C-17.3, C-26). `path_and_query` is the exact request-target the
  client sends: the URL path (including any path prefix present in `api`) followed by `?` and the query
  when there is one. The client emits query parameters in the order written in the API
  reference for each call (`after`, `limit`, `wait`; `namespace`, `after`, `limit`;
  `region`; `reservation`) and never percent-encodes (all values are `[a-z0-9._-]`).
- Timestamp: `(clock.now_unix_ms() + offset_ms) / 1000`, where `offset_ms` is the
  difference between the server's `Date` response header and the local clock, measured on
  the last session open and refreshed on every `unauthorized` (corrects clock skew beyond the
  server's 60 s window). This relies on the server setting `Date` from its own `Clock`, the
  clock it also checks request timestamps against (server.md S-16; C-23.5 item 8).
- Calls at the "ID token" level send `id_token` in the JSON body, or the header
  `fsync-id-token` when the body is CBOR or absent (API Conventions).
- Link clients send `authorization: FSync-Link <bearer>` and no MAC (C-14.6).

### C-7.3 Refresh and expiry

Lifetime comes only from `expires_at` (C-22 SI-1). Before each request: if
`now >= expires_at - min(5 min, (expires_at - opened_at)/5)`, open a new session first.
On `unauthorized` for a request: open a new session and retry the request once.

### C-7.4 Realtime handshake (API Realtime)

URL: discovery `realtime`, scheme rewritten `https → wss`, `http → ws`. Frames are CBOR
`[type: tstr, id: uint, body]`.

1. → `["HELLO", 1, {session_token, client_nonce: rng::random32()}]`
2. ← `["CHALLENGE", 1, {server_nonce}]`
3. → `["PROVE", 2, {mac}]`, `mac = session_key.connect_mac(&client_nonce, &server_nonce)`
   (crypto.md C-17.4, `"fsync connect v1"`, no TLS exporter; C-22 SI-2)
4. ← `["WELCOME", 2, {expires}]`

Client request ids start at 1 per connection and increase by one per client message that
expects a reply. Before `expires`, the client opens a new HTTP session and sends a new
`HELLO` on the same connection (API Realtime rules); if that fails it reconnects.

---

## C-8 Keyring

### C-8.1 Fetch and pin (spec 7.3)

1. `GET /v1/spaces/{id}/keyring` with `after = keyring_n - 1` when `keyring_n >= 1`,
   otherwise no `after` (full keyring).
2. When `keyring_n >= 0` the first returned entry MUST be index `keyring_n` with hash
   `keyring_hash` (`KeyringFork` otherwise); an empty body is `KeyringRollback`.
3. Also when `GET /v1/spaces/{id}` reports `keyring_n` below the pinned value, or equal with a
   different `keyring_hash`: `KeyringRollback` / `KeyringFork`.
4. Verify new entries in order (C-8.2), commit (C-5.3 item 1).

Every verified entry is persisted; the keyring is never truncated (spec 6.7).

### C-8.2 Per-entry checks

Done by `fsync_proto::keyring::KeyringState::apply(entry_bytes, device_validity)`
(encoding.md E-21; the same state machine the server runs), with the client supplying device
validity as a callback (C-6.7, with `k = n`, i.e. the state before the entry):

- every encoding.md L1 rule: canonical decoding, index, `prev` hash chain, `space_id`
  (genesis: C-22 SI-3), suite ≥ the genesis minimum and equal to the suite byte of every
  signature and key inside (encoding.md E-2.8);
- `log_seq` non-decreasing across entries;
- authority (spec 7.3): admin as of `n-1`; `checkpoint` by a checkpointer; `account-key`
  by the member it concerns; inherited admins of a mounted space count as admins;
- kind rules: genesis only at 0; epoch numbers consecutive from 0; a **run** of `member`
  removals ending at `n` MUST be immediately followed by one `epoch` entry at `n+1` that
  does not wrap to any removed member and carries a new DK and a non-null `mount_public`
  (C-22 SI-12; the same rule server.md S-9.3 step 8 enforces as adjacency). While the
  newest known entry is a removal, the client does not advance the pin past the entry
  before the run (the run and its epoch commit atomically, so the server always serves
  them together; seeing the run without its epoch later is `KeyringRule`);
- **classification of a direct `MemberAdd` by its `wraps` only** (encoding.md E-6.4,
  applied by `KeyringState::apply`; server.md K9 cites the same definition), whether or not
  it completes an invite (direct adds without an invite exist: machine accounts, links,
  server.md SI-40):
  - `wraps = []` → **history-less**: the record's `first_epoch` MUST equal the next epoch
    number, and the entry MUST be immediately followed by an `epoch` entry with a
    `HistoryBridge` and a non-null `mount_public` (a new mount pair, like a removal epoch),
    so the new member cannot recover the previous mount seed and with it the descendants'
    history. `KeyringState::pending_epoch()` is true after such an add, as after a removal
    run (encoding.md E-21.2); the client does not advance the pin past the entry before it
    while it is the newest known entry (same rule as for removal runs above);
  - non-empty `wraps` → with history: `wraps` MUST contain a `KeyWrap` of type `sek` for
    the epoch current at entry `n-1`;
  - when `invite_id` is non-null, `wraps = []` iff the invite's `with_history = false`
    (L2 in `apply`, using the invite it holds);
- every `epoch` entry whose `history` is a `HistoryBridge`, and every `epoch` entry that
  ends a removal run, has a non-null `mount_public` (encoding.md E-6.4/E-2.9 item 5,
  enforced by `KeyringState::apply` on both sides, server.md K4). This covers a
  descendant's history-break epoch after an ancestor's history-less add (C-14.1) without
  any cross-space knowledge;
- the server-checkable encoding.md E-6.4 L2 rules: epoch recipients (`EpochBody.wraps`,
  `[* MemberWrap]`, possibly empty) exactly equal to the non-inherited members (persons,
  machines, links), each with the member's current `key_id`/`key_gen`; `HistoryBridge.wraps`
  exactly the **non-inherited** members (persons, machines, links) with `first_epoch < e`,
  with the same `key_id`/`key_gen` rule (inherited members never receive bridge wraps; they
  recover through `HistoryBridge.parent_wrap`, C-8.4 step 3); `parent_wrap` non-null iff the
  space has a parent, and likewise `HistoryBridge.parent_wrap`; `mount_public` non-null per
  the rule above;
- (L2, client, `KeyringRule`) **account-key references** (encoding.md E-6.2/E-6.4; server.md
  S-9.3.1 enforces the same at commit with the subject's current `AccountState`, so a
  violation is tamper): for every person or machine `MemberRecord` (genesis members,
  `member` adds and changes) and every `account-key` entry, `(key_id, key_gen)` MUST be a
  generation present in the subject's chain at prefix `chain_len`
  (`AccountState::generation_at(key_id, chain_len)` is `Some` with generation `key_gen`),
  `chain_len` MUST NOT exceed the subject's chain length, and `AccountKeyBody.public` MUST
  equal the chain's public key for `(key_id, key_gen)`. The client checks this whenever it
  fetches or holds the subject's chain anyway: for C-6.7 (device validity of a signer) and
  before wrapping to that member (C-8.5, C-13.2, C-14). A subject whose chain the client
  never needs is not fetched for this check alone;
- (L1/L2, `KeyringRule`) a `GenesisBody.members` record of kind `link` with
  `inherited = true` is rejected: links are never inherited (server.md S-9.3.1 genesis
  check; C-14.2, C-14.6);
- (L2, client only; this client checks it when it can read the parent `P`'s keyring)
  **genesis copies the parent's membership** (spec 7.5 step 1; encoding.md E-6.4, server.md
  S-9.3.1 enforces the exact rule at commit): when `GenesisBody.parent = P`,
  `GenesisBody.members` MUST contain exactly `P`'s person and machine members (direct and
  inherited; links excluded) as of some prefix of `P`'s verified keyring, each with
  `inherited = true`, `first_epoch = 0`, and the same `member`, `kind`, `role`, `key_id`,
  `key_gen`, `chain_len`, `checkpointer`, `byte_limit` and `expires` as `P`'s record at that
  prefix. If this client has verified the `P` batch whose `mount` op names `S`, that prefix
  MUST be the batch's `keyring_len`; otherwise any prefix of `P`'s verified keyring that
  matches is accepted (refetch `P`'s keyring once if none does). No match → `KeyringRule`.
  See C-22 SI-36 for why the client cannot use "current at genesis" literally;
- L1 (encoding.md E-6.2, E-6.3): every `MemberRecord` with `inherited = true` has
  `first_epoch = 0`; every `ParentWrap` (in `EpochBody.parent_wrap` and
  `HistoryBridge.parent_wrap`) has `mount_key_id = ids::mount_key_id(mount_public)` and
  `mount_public`'s suite byte equal to the entry suite;
- (L2, client only; this client checks it when it is also a member of the parent `P`, i.e.
  can read `P`'s keyring) `ParentWrap.mount_public` is a genuine mount key of `P`: it equals
  `P`'s genesis `mount_public` or some `EpochBody.mount_public` of `P`'s verified keyring,
  and it is not older (in `P`'s keyring order) than the key named by the newest earlier
  `ParentWrap` of `S`. For `HistoryBridge.parent_wrap` the key MUST be the one named by
  `EpochBody.parent_wrap` of epoch `e-1` of `S` (the parent's mount key before its break
  epoch). If `P`'s verified keyring does not yet contain the key, the client fetches `P`'s
  keyring to its end (C-8.1) and re-checks; still absent → `KeyringRule`. If that fetch
  fails, nothing is decided and the entry is retried (client-28). Mismatch → `KeyringRule`. A
  member of `S` that cannot read `P` skips this check (the server checks only L1). This is
  the form encoding.md E-6.4 and E-18.5 adopt (the "current at the entry's anchor" wording is
  deleted there); C-22 SI-32 records why.

The recipient set of `InviteCreate.secret` is a writer rule (C-13.2), not a validity rule:
verifiers, this client included, do not check it (encoding.md E-6.4; a missing admin simply
cannot complete the invite).

Any failure is tamper (`KeyringSignature`, `KeyringChain`, `KeyringAuthority`,
`NonCanonical` for L1 decoding, `KeyringRule` otherwise): the server enforces the same
rules through the same validators (server.md S-9.3.1), so a served entry that breaks one is
never an honest member's mistake.

Client-side anchor check (fork detection between keyring and log; C-22 SI-24): for entry
`n` with `(log_seq, log_head)`:

- if `log_seq <= space.seq` and `log_seq >= space.base_seq`: `log_head` MUST equal
  `log_head[log_seq]` (zeros for 0), else `KeyringFork`;
- if `log_seq > space.seq`: store an `anchor_check` row; when the log verifier commits
  `seq = log_seq`, it compares and deletes the row (C-9.2 step 7).

### C-8.3 Keyring state used by the client

`keyring::KeyringState` (proto, encoding.md E-21; incremental, cloneable,
snapshot-encodable) answers, for any prefix length `k`: role of a member (direct or
inherited) and checkpointer flag; member kind (person, machine, link) and the account key
`(key_id, key_gen)` its wraps target (the public key to wrap to is never taken from the
keyring: for persons and machines it is the public key of generation `key_gen` of `key_id`
in the member's verified chain, looked up with `AccountState::generation_at` (encoding.md
E-21.1) after the C-8.2 account-key reference check; `AccountKeyBody.public` is only
compared with it; for links it is `LinkKeys.kem_public`); `min_chain_len(member, k)`
(C-6.7); newest
epoch number and the index of its entry; invites (id, email, role, history flag, expiry,
`secret` wraps, cancelled); checkpoints; policy; current mount public key and its
`mount_key_id`; owner; parent. `apply` returns an `Applied` summary (new epoch, members
added/removed, invite, checkpoint) that drives C-8.4 and C-12.4. The client keeps one
`KeyringState` per space in memory (restored from its snapshot encoding or rebuilt from
table 6 at open; it is small).

### C-8.4 Epoch keys

To obtain `SEK_e` of space `S` (memoised in `KeyCache`, persisted in table 9):

All unwraps use crypto.md's typed AD (C-0.1); `member` is the 32-byte member ID (account ID,
or `link_id` for links), `key_id`/`key_gen` are those named in the `MemberWrap`.

1. Direct wrap: the epoch-`e` entry's `MemberWrap` whose `member` is this account and whose
   `(key_id, key_gen)` private half this device holds → `kem_unwrap(akey, wrapped,
   EpochKeyToMember{space_id, epoch: e, member, key_id, key_gen})`.
2. Member-entry wrap: a `member` entry adding this account with history carries `KeyWrap`s
   of `SEK_e` and bridge keys to its account key → `kem_unwrap` with
   `EpochKeyToMember{..}` (type `sek`) or `BridgeKeyToMember{space_id, epoch, member,
   key_id, key_gen}` (type `bridge`).
3. History: if `SEK_{e+1}` is obtainable and epoch `e+1` carries a `HistoryWrap`,
   `SEK_e = sym_unwrap(SEK_{e+1}.history_key(), box, History{space_id, epoch: e+1})`. If
   epoch `e+1` carries a `HistoryBridge`, the bridge key `B_{e+1}` is unwrapped from one of:
   the bridge's `MemberWrap`s (`BridgeKeyToMember`, `BridgeKeyToLink`; non-inherited
   members with `first_epoch <= e` only), a `member` entry's bridge `KeyWrap`, or, for an
   inherited member of a space with a parent, the bridge's `parent_wrap: ParentWrap
   {wrapped, mount_public, mount_key_id}` (encoding.md E-6.3), opened with the parent mount
   seed found as in step 4 for that `mount_public` and `kem_unwrap(KemKeyPair::from_seed(seed),
   wrapped, BridgeKeyToParentMount{space_id, epoch: e+1, parent_space_id: P,
   mount_key_id})` (crypto.md 0x06). That key is the parent's mount key before the parent's
   own break epoch, so the seed comes from a parent epoch the inherited pre-break member
   already holds. Then `SEK_e = sym_unwrap(B_{e+1}, box, Bridge{space_id, epoch: e+1})`; if
   no bridge wrap is addressed to this account (or link or mount), epochs `<= e` are
   unavailable (`KeyUnavailable`).
4. Mount: if `S` has a parent `P`, the epoch-`e` entry of `S` carries `ParentWrap {wrapped,
   mount_public, mount_key_id}`. Find `P`'s newest epoch entry whose current mount public key
   after that entry (the newest non-null `mount_public` up to it, or the genesis one) equals
   `ParentWrap.mount_public`; obtain `SEK` of that `P` epoch (recursively), take the mount
   seed from its `mount_wrap` (below), and
   `kem_unwrap(KemKeyPair::from_seed(seed), wrapped, EpochKeyToParentMount{space_id,
   epoch: e, parent_space_id: P, mount_key_id})`.
5. Link: link clients unwrap the `MemberWrap` whose `member` is their `link_id` with the
   link KEM key: `EpochKeyToLink{space_id, epoch: e, link_id}`.

Order of attempts: 1, 2, 4, 3 (cheapest first; 3 walks down from the newest obtainable
epoch). With `SEK_e`, the epoch entry's three 73-byte `SymWrap`s under `K_meta =
SEK_e.meta_key()` give `STK = sym_unwrap(K_meta, stk_wrap, MetaStk{space_id, epoch})`,
`DK_e = sym_unwrap(K_meta, dk_wrap, MetaDk{..})` and the 32-byte mount seed
`sym_unwrap(K_meta, mount_wrap, MetaMountSeed{..})` (crypto.md C-5.5, C-12.3). Derived keys
come from `fsync_crypto::space` methods (`SpaceEpochKey::{op_key, file_key_wrap_key,
meta_key, history_key, live_root}`, `SpaceTagKey::node_tag`; C-23.1).

`KeyCache`: in memory, `(space, epoch) → SpaceEpochKey` plus derived `K_op`, the unwrapped
`STK`/`DK`/mount seed, and one `Arc<SpaceChunking>` per distinct DK
(`fsync_chunk::SpaceChunking::new(&dk)`, used for object chunks; page sealing goes
through the tree crate's `ChunkingCache`, which the client keeps one of per space and passes
with the newest DK,
C-11.1). Persisted SEKs are written in the same commit as the entry that made them
obtainable.

The **first obtainable epoch** of a space for this device is the lowest `e` for which
`SEK_e` is obtainable by 1–5; it is recomputed when keyring entries arrive. Ops under
epochs below it are never applied (C-9.3).

### C-8.5 Building entries and `KeyringAppend`

Every entry this client builds for space `S` in one request:

- `space_id = S`, `n = keyring_n + 1 + i` (i-th entry for `S` in this request),
  `prev` chained, `log_seq = space.seq`, `log_head = space.head` (the verified position;
  the server requires it to be the current head, C-23.5 item 1), `kind`, `body`,
  `account_id`, `device_id`, `sig = dsig.sign(KeyringEntry::SIG_CTX,
  &[&entry.signed_body()])` (or proto's `KeyringEntry::sign(&dsig)` builder, which does
  exactly this; never over `signing_input()`, which already contains the context and is for
  test vectors only, encoding.md E-3.2).
- The request carries `expect = { S: space.head }` for every space with entries **that
  already exists on the server** (redundant with exact anchoring but makes the failure a
  clean `head_conflict`). A space created by a genesis entry in the same request (promotion,
  C-14.2) gets no `expect` entry (server.md S-9.3 step 3 answers `not_found` for one); its
  entries are anchored at `(0, HEAD_0)`.
- **Size limits** (server.md S-9.3, normative, stated there together): 1..=4096 entries,
  0..=256 batches, and at most 33,554,432 bytes of encoded `KeyringAppend`
  (`len(cbor(KeyringAppend))`, entries and batches together; the `POST /v1/keyring` body
  limit and the realtime `KEYRING_APPEND` limit, S-11.1). Before sending, the client encodes
  the request and fails with `Error::TxTooLarge` (nothing sent) if it has more than 4096
  entries or 256 batches, or exceeds 33,554,432 bytes (prolly-tree.md PT-8.7 step 2).
  Rewrap batches after a history break (C-14.1) are never inside a `KeyringAppend`: they are
  ordinary log appends (C-9.6).
- **Public keys for KEM wraps** to a member (epoch wraps, bridge wraps, `MemberAdd.wraps`,
  `InviteCreate.secret`) come from the member's verified chain (C-8.3), never from a
  keyring body.
- Batches in the same request for `S` are built per C-9.5 with
  `keyring_len = keyring_n + 1 + (number of entries for S in this request)` and
  `seen = (space.seq, space.head)`; their seq will be `space.seq + 1, + 2, ...` because the
  server applies all entries before any batch (C-23.5 item 2).
- Sent with `POST /v1/keyring` (HTTP in this client). Retries per C-17. On success the client
  does not trust the response: it fetches the keyring and log and verifies its own entries
  like anyone else's.

Body contents per kind are encoding.md's; the client fills them as follows:

| Kind | Client fills |
| --- | --- |
| `genesis` | namespace, `members` (the owner record with its `key_id`/`key_gen`/`chain_len`; for a promoted child exactly the parent's current person and machine members, links excluded, as inherited records with `first_epoch = 0` and every other field copied, C-14.2), min suite 1, mount public (fresh pair), parent or null |
| `epoch` | `e`; `wraps` (`[* MemberWrap]`, sorted by member, possibly empty): `SEK_e` to every **non-inherited** member (person, machine) and every link, `EpochKeyToMember`/`EpochKeyToLink`; inherited members get nothing here (they read through `parent_wrap`); history: `HistoryWrap` (`sym_wrap(SEK_e.history_key(), SEK_{e-1}, History{..})`) or `HistoryBridge {box, wraps, parent_wrap}` (bridge key `B_e`, `box = sym_wrap(B_e, SEK_{e-1}, Bridge{..})`; `wraps`: `B_e` KEM-wrapped to exactly the **non-inherited** members, persons, machines and links, with `first_epoch < e` and their current `key_id`/`key_gen`; `parent_wrap`: when the space has a parent, `B_e` KEM-wrapped with `BridgeKeyToParentMount` to the key named by `EpochBody.parent_wrap.mount_public` of epoch `e-1`, i.e. the parent's mount key before the parent's own break epoch in the same request, else `null`); `stk_wrap`, `dk_wrap`, `mount_wrap` (73 B each, `MetaStk`/`MetaDk`/`MetaMountSeed` under `K_meta`); new `mount_public` when rotated (always in an epoch that ends a removal run and in every epoch with a `HistoryBridge`, C-8.2); `parent_wrap {wrapped, mount_public, mount_key_id}` when mounted (`EpochKeyToParentMount`; `mount_key_id = ids::mount_key_id(mount_public)`), see the target rule below |
| `member` | account or link, kind, role, direct/inherited (`first_epoch = 0` for every inherited record, encoding.md E-6.2 L1), first readable epoch, expiry (machine), writer limit, key `(key_id, key_gen)` the space wraps to, `chain_len` = the member's chain length this device verified, history wraps |
| `invite` | C-13.1, C-13.2 |
| `account-key` | own account, `key_id` (stable), new `key_gen` and `public`, `chain_len` = own pinned chain length after the rotation |
| `checkpoint` | C-12.2: `{seq, head, edges_hash, state_hash, manifest_id}` |

**`ParentWrap` target** (encoding.md E-6.3; spec 7.5 "a member of S′ alone can rotate S′"):
the key a writer wraps `SEK_e` of child `S` to is

1. the parent's mount public key after the parent's entries in the same request, when this
   device can read the parent's keyring (it is a member of the parent): the newest non-null
   `mount_public` up to and including any parent epoch entry earlier in this request, else
   the parent's verified current one;
2. otherwise, and whenever the verified parent keyring does not contain it, the
   `mount_public` of the newest `ParentWrap` in `S`'s own verified keyring (genesis
   promotion epoch 0 included). A former member of the parent holds such an old keyring.

Rule 2 is correct because every parent mount rotation (removal of a member or link, grant
without history, C-14.1, C-14.3) re-keys all descendants in the same request, so `S`'s newest `ParentWrap`
always names the parent's current key. `ParentWrap.mount_public` is that key's encoded
bytes and `mount_key_id = ids::mount_key_id(mount_public)`.

---

## C-9 Log

### C-9.1 Positions

An empty log has `seq = 0` and head `0^32`. The first batch has `seq = 1`. A device's first
batch in a space has `device_seq = 1`. A batch signed with nothing verified has
`seen_seq = 0`, `seen_head = 0^32`. (C-22 SI-6; assumed identical in proto and server.)

### C-9.2 Verification (spec 6.5), per `LogRecord (seq, head, batch_bytes)`

Pre-state: `space.{seq, head, base_seq}`, verified keyring of `K_v = keyring_n + 1` entries.

0. Order: `seq` MUST be `space.seq + 1`. If `seq <= space.seq`: the record must equal what
   was verified (`head == log_head[seq]`), else `NotExtending`; skip it. If
   `seq > space.seq + 1`: gap; discard and refetch over HTTP from `space.seq`.
1. Decode `Batch` with proto's `log::verify_batch_static(bytes, &S, min_suite, key)`
   (encoding.md E-21.3; `min_suite` from the genesis, `key` the closure of step 2): canonical
   decoding (re-encoding MUST reproduce `batch_bytes`) and every encoding.md L1 rule of the
   batch and its ops, including `version_id` recomputation and kind/`plain` consistency
   (E-8.2), `len(ct)` a multiple of 256 and ≥ 256 (E-9.4), and suite ≥ the space minimum
   and equal to the suite byte of every signature inside (E-2.8). Any failure is
   `NonCanonical` (tamper: the server runs the same validators before committing, server.md
   S-9.2). `batch.space_id == S` (`WrongSpace`; `verify_batch_static` is given `S`).
   `h = log::next_head(&space.head, &batch.id())`, i.e.
   `H("fsync log head v1" || head_{seq-1} || batch_id(batch))` with
   `batch_id = H("fsync batch id v1" || cbor(batch))` over the full canonical batch
   including `ops` and `sig` (encoding.md E-10.3/E-10.4; `HEAD_0 = 0^32`, first seq 1).
   The client computes heads only through `log::next_head`. `h == head` (`HeadChain`).
2. `batch.root == merkle_root(batch.ops)` (`MerkleRoot`; checked inside
   `verify_batch_static`, reported separately). The `key` closure receives
   `(account_id, device_id, keyring_len)`: if `keyring_len > K_v` it returns
   `BatchError::KeyringAhead`, and the client fetches the keyring (C-8.1) and retries this
   record; if still greater, it stops the space without a tamper report
   (`KeyringIncomplete` status; retried on the next sync round). Otherwise it checks device
   validity of `(account_id, device_id)` at `k = keyring_len` (C-6.7) (`DeviceNotValid`) and
   returns that device's `dsig_public`; `verify_batch_static` then checks the composite
   signature as `pk.verify(Batch::SIG_CTX, &[&batch.signed_body()], &sig)`
   (`BatchSignature`). The client never passes `Batch::signing_input()` to crypto (it
   already contains the context; test vectors only, encoding.md E-3.2).
3. Role of `batch.account_id` at prefix `keyring_len` is writer, admin or owner, direct or
   inherited; a machine member is accepted only as reader/writer (`RoleAtKeyring`).
3a. Epoch: every op has `op.epoch == e*`, the newest epoch at prefix `keyring_len` (spec 4.4
   "new writes MUST use the newest epoch"; server.md S-9.2 step 7 rejects any other batch).
   A served batch with any other `op.epoch` is tamper (`EpochAtKeyring`), checked here
   before any op is applied, never `FaultyOp` (C-22 SI-31, encoding.md E-2.8).
4. Anchors (exact anchoring, C-22 SI-5): with `E_j` the verified entries,
   (a) if `keyring_len >= 1`: `E_{keyring_len-1}.log_seq < seq`;
   (b) if `K_v > keyring_len`: `E_{keyring_len}.log_seq >= seq`
   (`KeyringAnchor`). (a) says the batch does not claim an entry committed after it; (b)
   says no entry committed before it was left out, so a removed writer's batch cannot be
   placed after the removal.
5. `device_seq`: if `dev_seq[device]` is known, `batch.device_seq == dev_seq + 1`; if
   unknown and `space.base_seq == 0`, `batch.device_seq == 1`; if unknown and the space was
   bootstrapped from a checkpoint (`base_seq > 0`), any value ≥ 1 is accepted
   (`DeviceSeq`; C-22 SI-7).
6. `batch.seen_seq < seq`; if `seen_seq >= space.base_seq`, `seen_head == log_head[seen_seq]`
   (zeros for 0) (`SeenHead`); if `seen_seq < base_seq` the check is skipped and counted in
   `debug_state`.
7. Every `anchor_check` row with `log_seq == seq` MUST equal `h` (`KeyringFork`).
8. Own batch: if `batch.device_id` is this device and an `own_batch` row exists for
   `device_seq`, `batch.id()` MUST equal its `batch_id`; equal → the intent
   committed. For a mismatch, check for a pending write as described in
   Implementation note e2e-8. An unexplained mismatch is a `DeviceSeqCollision`.
   A batch from this device with no
   `own_batch` row (local store restored from backup) sets `space.device_seq =
   max(space.device_seq, batch.device_seq)`.

Then apply the ops (C-9.3) and commit (C-5.3 item 2). Consecutive records may be verified
and committed in groups of up to 256 records or 4 MiB.

### C-9.3 Applying ops

For op `i` of a verified batch at `seq`, with `e* =` newest epoch at prefix `keyring_len`:

Envelope-level L1 rules (suite, `version_id`, `ct` length, `plain` shape) were already
checked as part of the batch (C-9.2 step 1); a failure there is tamper, never `FaultyOp`.

0. **Key availability** (not deterministic across members, so never turned into an
   effect): if `op.epoch` is below this device's first obtainable epoch (C-8.4), the op is
   **not applied at all** — not as an effect, not as a no-effect. A client in this
   situation must not be replaying this range: it starts from a checkpoint it can open
   (C-9.7 case 3) and never verifies or objects to a checkpoint whose range contains such
   ops (C-12.4). Reaching this step during replay means the bootstrap rule was violated;
   the client stops applying the space (`KeyUnavailable` status, no tamper report) and
   re-bootstraps.
1. With the key held (`op.epoch == e*` was already enforced as tamper in C-9.2 step 3a):
   `(header, body) = fsync_proto::op::open_op(&K_op(e*), &space_id, &env)` (AEAD with
   `OpEnvelope::ad`, then `unpad_payload` and decoding); then the remaining L3 checks of
   encoding.md E-9.3. Any failure → the op has no effect (`Input::Invalid(Undecryptable |
   Malformed)`); emit `FaultyOp`. Deterministic: every member holding `SEK_{e*}` reaches the
   same decision, and the batch is authentically signed by a member.
1a. Engine version (encoding.md E-9.2 is normative, E-9.3 L3): `V` =
   `PolicyBody.min_engine[header.engine]` of the newest `policy` entry with index
   `< batch.keyring_len`, or 1 if there is none or it has no such key. The payload takes
   effect iff `header.engine_version <= V` (a `u32`), and it is interpreted with the
   semantics of its own `engine_version`; `engine_version > V` → `Input::Invalid(EngineVersion)`
   (no effect on every client; no `FaultyOp` event, a newer writer is not faulty). There is
   no lower bound: a payload with
   `engine_version < V` is applied. Independently, if the current policy's
   minimum exceeds 2 for `fsync-tree` or 1 for `loro`, refuse
   the space with `UnsupportedEngine`. This is a compatibility failure.
2. Dispatch on `kind` (every input is passed to the reducer at `OpPos {seq, idx: i}`):
   - `tree`, `meta` → `fsync_tree` reducer (`apply(seq, i, op)`), which also checks
     `node_tag == MAC(STK, node_id)`. Before dispatch, check every `meta` op
     that names `fsync.trash.discarded`, including removal with `null`.
     Require a non-root node, the space owner's signature and a tree
     minimum of at least 2 at the batch's keyring position. Otherwise
     pass `Invalid(Malformed)` for the whole op and emit `FaultyOp`.
   - `version`, `tombstone`, `moved` → `version_id` was recomputed in step C-9.2.1 (L1);
     check the body's `node_id` against `node_tag` (L3); for `version`, `FK =
     sym_unwrap(K_fk(e*, node), fk_wrap, FileKey{space_id, epoch: e*, version_id})`
     (73-byte `SymWrap`; a failure is step 1's no-effect); write `VersionRecord`; feed
     the reducer's version heads (spec 8.2). A `moved` op on a node without versions has empty `parents` (encoding.md E-8.1
     `MovedPlain.parents: [* h32]`). An `edges_hash` is only checked when the manifest is
     read (C-10.4).
   - `rewrap` → `FK = sym_unwrap(K_fk(e*, node), fk_wrap, FileKey{space_id, epoch: e*,
     version_id})`; record it for the named `version_id` (used when an older epoch is
     unavailable to this member).
   - `mount` → reducer (mount node pointing at the child space; C-11.5).
   - `doc` → the [document fold](../../../crates/fsync-client/src/document/fold.rs)
     checks the supported Loro update against the previous verified image and
     batch device. `TreeState::apply_document` receives the accepted digest.
     Malformed updates become invalid operations with a `FaultyOp` event.
     Persist only images for operations with `Outcome::Applied`.
   - `snapshot` → `Input::Snapshot` when the header names a document,
     including a promoted root. Check sequence and digest on a scratch tree,
     open a current candidate and verify its image before applying it.
     A null `doc_id` denotes a space-wide reference with `Input::NoTreeEffect`.
     Stream and blob batches validate that companion object reference separately.
   - `objection` → `Input::NoTreeEffect`. Record it and emit `CheckpointObjection`.
   - `view` → `Input::NoTreeEffect`. A companion root metadata descriptor makes
     the signed publication discoverable through checkpoints.
   - An unsupported payload kind has no effect and raises `FaultyOp`.
   - Before dispatch, validate each batch containing the reserved
     `fsync.stream.v1` metadata operation as a complete event. The verified
     journal stores the encrypted envelopes under a private stream index.
     See [client-25](#implementation-note-client-25-current-sdk-and-replay-rules).

### C-9.4 Persistence, non-extending views, faults

- After every commit, `(space.seq, space.head)` is the highest verified pair. Any later view
  that does not extend it is rejected: a record at `seq <= space.seq` with a different head
  (`NotExtending`), `SpaceSummary.seq < space.seq` (`LogRollback`), a record at
  `space.seq + 1` whose head does not chain from `space.head` (`HeadChain`).
- On any tamper finding for space `S`: write `SpaceRecord.fault`, stop verifying and
  flushing `S`, emit `Event::Tamper`, keep serving local reads of the last verified state
  (marked faulted in `SpaceInfo`). Clearing a fault is a manual host action
  (`Sync::clear_fault(space)`). It wakes the sync loop. The next sync verifies
  from the same pinned state and reports any repeated finding. There is no
  automatic recovery.
- Tamper findings in an account chain fault every space whose verification needed it.

### C-9.5 Building and signing a batch

Input: an intent's plaintext ops (C-16.1), the space state, this device's identity.

1. `e* =` newest epoch of the verified keyring; `keyring_len = keyring_n + 1`.
2. Seal each op with `fsync_proto::op::seal_op(&K_op(e*), &space_id, envelope_fields,
   header, body) -> OpEnvelope` (encoding.md E-16; `envelope_fields` = `version = 1`,
   `suite = 1`, `kind`, `epoch = e*`, `node_tag`, `plain`; `header` per E-9.2 with
   `engine_version` equal to the tree policy version (initially 1, then 2)
   for non-document operations and 1 for `loro`; built on `OpEnvelope::ad`, `pad_payload` (256 B) and `aead` with a
   random nonce). For `version`/`rewrap` the
   payload's `fk_wrap` is built at this point: `sym_wrap(K_fk(e*, node), FK,
   FileKey{space_id, epoch: e*, version_id})` (73 B, crypto.md C-12.3).
3. `device_seq = space.device_seq + 1`, `seen_seq = space.seq`, `seen_head = space.head`.
4. `root = merkle_root(ops)`; `sig = dsig.sign(Batch::SIG_CTX, &[&batch.signed_body()])`
   (or proto's `Batch::sign(&dsig)` builder, which does exactly this); encode.
5. If `len(encoded) > limits.max_batch_bytes`: fail the intent with `TxTooLarge` (cannot
   happen for intents admitted by `Tx::commit`'s estimate unless the keyring grew).
6. Commit (C-5.3 item 3): intent `signed = {bytes, device_seq, keyring_len, epoch}`,
   `own_batch[device_seq] = {batch.id(), intent_id}`, `space.device_seq = device_seq`.
   Only then send.

Re-signing (after `stale_keyring`, or a definitive rejection that left the server's
device sequence unchanged): delete the `own_batch` row, set `space.device_seq` back to
`signed.device_seq - 1`, clear `signed`, and build again from step 1 in one commit. An
intent whose send outcome is unknown is never re-signed; it is resent byte for byte until a
definitive answer (C-17.1).

### C-9.6 Sending

`POST /v1/spaces/{id}/log` with the CBOR batch (realtime `APPEND` is used only by the raw
E2E test, C-20 E-15). `LogAppendResponse {seq, head}` is not trusted: the intent stays
until the batch is seen and verified in the log (C-9.2 step 8). The response only triggers
an immediate log fetch.

### C-9.7 Bootstrapping from a checkpoint

Used in three cases:

1. `GET /v1/spaces/{id}` shows `oldest_seq > space.seq + 1` (or a log read returns
   `seq_truncated`);
2. a new member of a space whose `oldest_seq > 1`;
3. **key-limited replay**: the log is not truncated, but this device's first obtainable
   epoch `f` (C-8.4) is above 0, so some retained ops are under epochs it cannot decrypt
   (spec 4.4). This includes returning members who missed a history break.
   An admin can only share the history they hold. A direct grant with
   history can therefore have a positive `f` even with `first_epoch` set to zero.
   Replaying from genesis would build a different tree from everyone else's.
   The client MUST instead start from the newest
   checkpoint whose `CheckpointRoot` it can open, i.e. one signed with newest epoch `>= f`
   (the post-break checkpoint the granting admin writes, C-14.1, prolly-tree.md PT-8.8),
   even though older batches are retained. Until such a checkpoint exists in the verified
   keyring, the space shows `KeyUnavailable` status, is not applied, and is retried when
   keyring entries arrive. Writes are queued but not signed meanwhile.

Steps:

1. `GET /v1/spaces/{id}/checkpoints`; choose the newest checkpoint `c` with
   `c.seq >= space.seq`, no objections, and (case 3, and always when `f > 0`) whose epoch
   `e(c)` (newest epoch before its keyring index) is `>= f`; if every candidate has
   objections, take the newest and mark the space `disputed` in `SpaceInfo` (spec 6.7
   "clients MUST report"). The checkpoint is valid only if its keyring entry
   (`c.keyring_n`) is in the verified keyring with the same `seq`, `head`, `manifest_id`
   and `state_hash` as the list item; otherwise `KeyringRule`. The API `Checkpoints` item
   (server.md S-10.5.9) has no `edges_hash`; the client takes `edges_hash` from the
   verified keyring entry `c.keyring_n` (`CheckpointBody.edges_hash`).
2. Set `space.seq = c.seq`, `space.head = c.head`, `base_seq = c.seq`, clear `dev_seq` rows,
   keep `log_head[c.seq] = c.head`.
3. Load the checkpoint (C-12.3) and set `tree_base`; then fetch the log after `c.seq`,
   verify it (C-9.2) and apply it. If the `CheckpointRoot` cannot be opened although this
   device holds `SEK_{e(c)}`, or its `seq`/`state_hash` differ from the entry: object
   (C-12.4 step 3) and try the previous eligible checkpoint.
4. Reconcile signed intents against the log before retry. Validate unsigned
   document drafts against the retained base and reapply compatible edits
   before signing. Preserve incompatible drafts for explicit recovery. Check
   the history generation on guarded streams and catalogue writes (client-25).

Only when `oldest_seq <= 1` **and** the first obtainable epoch is 0 does the client replay
from genesis.

---

## C-10 Objects

### C-10.1 `put`: the local part (returns after this; spec 13.2)

Under the space mutex:

1. Resolve the parent path in the overlay (C-11.3); plan `tree` create ops for missing
   folders (fresh random `node_id`s). For the last component: if a non-deleted child of
   kind file with that name exists (lowest `node_id` wins), this is a new version of it;
   otherwise plan a `tree` create of a file node.
2. `parents` = the node's current winner head in the overlay (one parent; a plain write
   while in conflict keeps the other heads alive, spec 8.2), or empty for a new node.
3. `FK = FileKey::generate()`; take the newest epoch's `Arc<SpaceChunking>` from `KeyCache`
   (C-8.4); stream the source through `fsync_chunk::ObjectWriter::new(chunking, fk)`
   (chunker.md C-16): call `write(input)` repeatedly with the bytes read from the source
   (it consumes a prefix each time) and write every `SealedChunk` in the returned
   `WriteProgress.sealed` with `blob_put(Pending, id, container)`. `finish(media_type)`
   returns `FinishedObject {sealed, manifest_id, manifest, edges, edges_hash, size}`; its
   `sealed` (remaining data chunk, last sub-manifest, root manifest last) are written the
   same way. Objects below 4096 bytes are inline (no data chunks; chunk crate decides,
   spec 5.3).
4. `node_tag = STK.node_tag(&node_id)` (crypto `SpaceTagKey::node_tag`); `UploadJob` (C-16.1) with
   `locality = node_tag`, chunks in upload order: data chunks in edge order, then
   sub-manifests, then the root manifest chunk.
5. Ops (plaintext, C-16.1): folder creates, file create (if new), `version` {manifest_id,
   edges_hash, parents, version_id, fk, name = last path component, mtime (option or
   clock), size, media_type (option or `application/octet-stream`)}, then one `meta` op per
   `opts.meta` entry.
6. One commit: `outbox` intent, `pending_obj` job, local `VersionRecord` (seq `u64::MAX`),
   `meta.next_intent`. Then rebuild the overlay (C-11.2), wake the outbox, return the `Node`.

### C-10.2 Upload (outbox worker, before signing)

For each `UploadJob` of the intent, resuming at `uploaded`:

1. **Have.** `POST /v1/spaces/{id}/chunks/have {chunk_ids}` for the not-yet-uploaded chunk
   IDs in slices of `HAVE_SLICE`. Chunks the server has are skipped.
2. **Reserve and upload.** Group the remaining chunks, in order, into requests of at most
   `UPLOAD_REQUEST_MAX` ciphertext bytes. For each group:
   `POST .../reservations {bytes: Σ len(ciphertext)}` (C-22 SI-19), then
   `PUT .../chunks?reservation=<id>` with body `application/cbor-seq` of
   `[chunk_id, locality, ciphertext]` (ciphertext read from `Pending` blobs). One
   reservation is used for one completed `PUT` (C-22 SI-20). Cancellation, a transport
   failure or a temporary response (`internal`, `unavailable` or `rate_limited`) can
   leave the reservation open. Remember it in memory for up to 23
   hours, and use it for the next group in the space that starts with the same chunk and
   is no larger. Chunks are staged in order, so nothing was consumed while the first one
   is missing. `reservation_exceeded` or `invalid_request` for such a retry → reserve
   again, once. Every chunk ID in `staged` is
   done; `failed` is handled per C-17. Persist `uploaded` after each group.
3. **Edges.** `POST .../manifests/{manifest_id}/edges` in slices of `limits.edge_slice`:
   `{offset, chunk_ids, final, edges_hash}` (`edges_hash` on offset 0 only, as hex).
   The last slice MUST return `state: "ready"`. An empty edge list (inline object) is one
   call `{offset: 0, chunk_ids: [], final: true, edges_hash}`. Only the root manifest
   registers edges; its edge list (from the chunk crate) covers data chunks and
   sub-manifests.
4. `edges_done = true`; `Pending` blobs of the job are moved to `Cache` (re-put as `Cache`,
   then delete `Pending`) when the intent commits.

Intents that reference only existing live manifests in the same space (restore, resolve,
undelete, rewrap) have no upload jobs (spec 10.4: same-owner live manifests need no edges).

### C-10.3 Version ops

`plain` = `VersionPlain {parents, edges_hash, version_id, manifest_id}` with
`version_id = ids::version_id(node_tag, manifest_id, sorted parents)`; `ct` payload =
`VersionBody` (spec 8.1 fields) with `fk_wrap` = the 73-byte `SymWrap` of FK under
`K_fk(e*, node_id)` built at signing time (C-9.5). Tombstone: `TombstonePlain {parents,
version_id}` with `TOMBSTONE_MARKER` in place of `manifest_id` in the `version_id`
preimage; it has no `edges_hash` and requires at least one parent (encoding.md E-8.1,
`[+ h32]`). `moved`: `MovedPlain {parents, version_id}` with `MOVED_MARKER`, payload
`MovedBody {node_id, dest_space}`; `parents` may be empty (a node without versions, e.g. a
folder), giving `version_id = H("fsync version id v1" || node_tag || MOVED_MARKER ||
u32le(0))`.

### C-10.4 Read

1. Pick the version: `Node::read` uses the winner head of the overlay (highest seq; local
   pending versions rank above all committed ones); `VersionView::read` uses the given one.
   Need `manifest_id`, FK and `edges_hash` from the `VersionRecord`, or from the tree
   record's `Head` (PT-5.3) when the version op is not local (history behind a checkpoint):
   FK = `sym_unwrap(K_fk(SEK_{fk_epoch}, node_id), head.fk, FileKey{space_id, epoch:
   fk_epoch, version_id})` (`head.fk` is a 73-byte `SymWrap`). No FK → `KeyUnavailable`.
2. Root manifest: `Cache`/`Pending` blob, else `POST .../chunks/read {manifest_id, chunks:
   [{chunk_id: manifest_id}]}` (C-22 SI-8). `Manifest::open_root(&fk, &manifest_id,
   container)` checks the ID and every tag (chunker.md C-16). Sub-manifests are fetched
   the same way, with `manifest_id = root`, and opened with `SubManifest::open(&sub_ref,
   container)`.
3. `edges_hash` check, once per version per process: `fsync_chunk::edges_hash(
   &edge_list(&manifest, &subs)?)` compared with the version's `edges_hash`. Mismatch →
   `Error::FaultyWriter` and `Event::FaultyWriter` (spec 5.3); the read fails.
4. `plan_range(&refs, range)` (chunker.md C-16) maps the range to `ReadSpan`s. Fetch
   missing chunks with `chunks/read`, grouping up to 32 MiB per request, whole chunks when
   the chunk overlaps more than half the requested range, else
   `first_segment..=last_segment`. Whole chunks are opened with
   `open_data_chunk(&chunk_ref, container)` (ID + all tags) and cached in `Cache`;
   segment reads use `open_data_segments(&chunk_ref, first, last, bytes)` (tags only) and
   are not cached.
5. A `307` response is followed with an unauthenticated `GET` of `location`.
6. `not_found` from `chunks/read` → `Error::VersionGone` (retention removed it).

### C-10.5 Restore, resolve, delete, undelete

- `restore(v)` creates a version whose parents are every current head. For a published
  version it reuses the manifest, edges, file key and metadata of `v` (spec 8.3). A
  `missing_chunk` rejection drops that reference and emits `WriteBlocked`.
  A local upload can outlive its server reservation. When the source still has a
  pending upload job, the client streams its verified bytes into a fresh manifest
  under the current epoch, keeping the original metadata. Each job owns a separate
  reference to any shared chunks. Discarding one leaves the other intact.
- `resolve(keep)`: `keep` MUST be a head; same as restore with `parents` = every head.
- `delete()`: if the node has at least one head, a `tombstone` op with `parents` = every
  head; then, always, a `tree` delete op (prolly-tree.md PT-7.4). A node without versions
  (folder, empty document) gets only the `tree` delete: `TombstonePlain.parents` is
  `[+ h32]` (encoding.md E-8.1). `delete()` is one intent, hence one batch (C-16.1), that
  contains exactly the `tombstone` op and its `tree` delete, both with the node's
  `node_tag`, and nothing else; the `tree` op's `ct` is one 256-byte padded block
  (`len(ct) == 256`). Such a batch is free while over quota (server.md S-9.5.4: every op a
  `tombstone`/`objection`, or a 256-byte `tree` op whose `node_tag` equals a `tombstone`'s
  in the same batch; spec 11.4 "tombstones MUST be accepted"), so a delete never waits on
  the small-op allowance. A `tree`-only delete (node without versions) is not free and
  falls under the allowance (C-22 SI-37).
- `undelete()`: `tree` restore op; if the node's head is a tombstone, also a version op
  whose only parent is the tombstone and whose content is the newest content version
  before it. A node deleted without a tombstone gets only the `tree` restore.

### C-10.6 Chunk cache

`Cache` blobs are keyed by chunk ID; they hold verified ciphertext (never plaintext), so a
cache hit still decrypts and checks tags.

---

## C-11 Tree integration and paths

### C-11.1 Page store

The client implements `fsync_prolly::{PageStore, PageSink}` (prolly-tree.md PT-4.1):

- `get_pages(via, ids)`: for each id, `Page` blob, else `Cache` blob, else one
  `POST .../chunks/read {manifest_id: via, chunks: ids}` for the missing ones (`via` is the
  parent page or the `CheckpointRoot` ID, PT-4.3); fetched pages are stored as `Cache`.
  The store returns ciphertext; the tree crate opens it.
- `put_pages(pages)`: `Page` blobs (pages sealed by this client for its own checkpoints).
- Keys: `fsync_tree::tree_keys(&STK)`.
- Page crypto: pages are sealed only with `fsync_chunk::seal_data_chunk` and opened
  only with `fsync_chunk::open_data_chunk_unsized(&id, &ck, &nonce, container)`
  (chunker.md C-16.3/C-16.4), inside the prolly crate; never with `open_data_chunk`, since a
  `PageRef` has no length. A `PageRef` is
  `[chunk_id: bstr .size 32, ck: bstr .size 32, nonce: bstr .size 19]`, built from the
  `ChunkRef` that `seal_data_chunk` returns; the 19-byte nonce prefix is needed because it
  cannot be recovered from `CK` (chunker.md C-9.2). The same three-element form is the
  `root` of a `CheckpointRoot`. Sealing uses the newest epoch's DK: the client calls
  `TreeState::checkpoint(&mut chunking_cache, &dk_newest)` (prolly-tree.md PT-9.2; the
  space's `ChunkingCache` holds one `Arc<SpaceChunking>` per DK) and passes
  `chunking_cache.get(&dk)` to the prolly `seal(u, &SpaceChunking, ..)`/`Builder` (PT-9).
- The tree crate's `PageCache` budget: 64 MiB native, 16 MiB wasm (PT-4.2).

### C-11.2 Verified tree, persisted overlay, provisional layer

- **Verified state** = `fsync_tree::TreeState`: a base (`Reader` on a checkpoint's root,
  or the initial tree, PT-5.4) plus the tree crate's overlay of every key changed since the
  base (PT-8.6). The client persists it: `SpaceRecord.tree_base` (C-5.2) and table
  `tree_overlay` (C-5.1), updated in the same commit as each verified group of batches
  (C-5.3 item 2) from the keys the reducer changed (`TreeState::take_dirty()`, prolly-tree.md PT-9.2).
- Ops are fed as `fsync_tree::Input` values built by the client from the envelope and
  decrypted payload (C-9.3), at `OpPos { seq, idx }`.
- **Rebase**: after a checkpoint is produced or verified (C-12), the base becomes that
  checkpoint and the overlay is rebuilt by folding the retained tail `(c.seq, space.seq]`
  from table `batch_log` (C-5.1) onto it.
- **Provisional layer**: an in-memory copy of the verified state's overlay with every outbox
  intent's ops applied in intent order at provisional positions
  `OpPos { seq: space.seq + k, idx }` for the k-th intent. It is rebuilt after every verified
  commit and every new or cancelled intent, and is what reads, path resolution, `versions`,
  `conflicts` and `list` use.
- A `Tx` resolves paths against the provisional layer plus its own staged ops.

### C-11.3 Paths

- A path is UTF-8, starts with `/`, components separated by `/`, no empty component, no
  `.` or `..`, no NUL. `"/"` is the space root. No Unicode normalization in the path resolver. Names compare
  byte for byte.
- A component resolves to the non-deleted child with that exact name; if several, the one
  with the lowest `node_id` (spec 7.1: applications order duplicates by `node_id`).
  Deleted nodes are invisible to path resolution but reachable by `node_by_id`.
- Creating a folder or file never checks for a concurrent duplicate on the server: two
  devices creating `/a` produce two nodes, and paths resolve to the lower `node_id`.
- For a listing, keep one provisional tree for the whole call. Read up to 512
  names at a time and fetch their node records together with `records_by_id`.
  The overlay takes precedence over the checkpoint. Keep the order of the
  names and check that each record is live and matches its parent and name.
  Continue after the last (name, ID) pair. Sharing walks use the same reads
  and stop at mounts. The batch size does not limit the length of the list.

### C-11.4 Space names

- The space root is the tree crate's fixed root node (`NodeId([0; 16])`, C-23.4). A space's
  name is the metadata field `fsync.space.name` (text) on the root node, set by a `meta` op
  in the first batch the creating device writes. Names never reach the server in plaintext.
- `Sync::space(name)`: (1) `space_name` cache; (2) else page through
  `GET /v1/spaces?namespace=<config.namespace>`, and for each space with
  `owner = own account` and `parent = null` not yet named locally, sync it (C-15.3) and read
  the root's `fsync.space.name`. (3) Among writable roots, prefer one using the
  primary key. Break ties by the lowest `space_id`. This keeps the personal root
  selected when recovery also restores direct grants for other applications.
  (4) With no match, use `create_space(name)` (C-18.5). Duplicate roots remain
  visible in `spaces()`. A read-only grant can open a space by ID but cannot
  select it as a writable home.

### C-11.5 Mounts

A `mount` node names a child space (encoding.md `mount` plain/payload). Path resolution
that reaches a mount continues at the child space's root; operations below it are routed to
the child space's handle (its own outbox, batches and keys). The child is followed
automatically when the parent is.

---

## C-12 Checkpoints (spec 6.7)

### C-12.1 When

A client checkpoints space `S` when all hold: it has the checkpoint role at the current
keyring (owner, admin, or checkpointer flag); `S` is caught up (last fetch returned no newer
batch), not faulted, and has no checkpoint attempt in flight; `space.seq > last.seq`; and
`space.seq - last.seq >= checkpoint_every_batches` or
`now - last.at_ms >= checkpoint_every_ms`. `last` is the newest verified checkpoint entry
(`at_ms` = its `signed_at` from `GET .../checkpoints` when known, else the local time the
entry was verified); for a space without checkpoints, `last = (seq 0, at_ms = time the
space was first verified locally)`. After the condition first holds, wait
`CHECKPOINT_JITTER` and re-check (another member may have checkpointed). Evaluated after
each verified commit and every 60 s.

### C-12.2 How (prolly-tree.md PT-8.3; the client owns the loop)

1. Settle pending document work. Stage encrypted snapshots for documents
   changed since their last covering snapshot. Release the mutex during
   upload, verify the signed batches and check again for concurrent edits.
   Stop if the same unresolved state persists. The sync loop never waits
   for the outbox here. Its attempts leave the snapshots to the worker,
   which resumes them once verified. `flush()` settles. Under the space mutex,
   require an empty `TreeState::unsafe_documents()` before signing and take
   `c = space.seq`, `h = space.head`. See [document checkpoints](../document-checkpoints.md).
2. `pages = TreeState::checkpoint(&mut chunking_cache, &dk_newest)` (prolly-tree.md PT-9.2;
   the space's `ChunkingCache` and the newest DK, C-11.1; seals only new pages with
   `seal_data_chunk`, reuses unchanged `PageRef`s, rebases the state; PT-3.7).
3. `n = keyring_n + 1`; `e` = newest epoch among entries `< n`;
   `(manifest_id, object) = checkpoint::seal(K_ckpt(SEK_e), space_id, e, CheckpointRoot{seq:
   c, state_hash, root, level, count})`, `root` = the root page's
   `PageRef [chunk_id, ck, nonce]` (C-11.1);
   `(edges, edges_hash) = checkpoint::edges(&cp)`, i.e. `edges_hash([root page chunk_id])`.
4. Upload (C-10.2 machinery) with `locality = MAC(STK, "fsync tree locality v1")`
   (PT-4.4): `chunks/have` then `PUT` of the new pages depth-first (parent before children),
   then the `CheckpointRoot` object; register edges bottom-up for every new page with a
   non-empty edge list (branch pages: child chunk IDs), then the `CheckpointRoot` (edge list
   `[root page chunk_id]`, `checkpoint::edges`).
5. `POST /v1/keyring {entries: [checkpoint {seq: c, head: h, edges_hash, state_hash,
   manifest_id}], expect: {S: h}}` (C-8.5; `log_seq = c`). `edges_hash` is
   `checkpoint::edges(cp).1` from step 3 (encoding.md E-6.3 `CheckpointBody`); the server
   requires it to equal the `edges_hash` registered for `manifest_id` in step 4 (server.md
   S-9.3.1).
6. `head_conflict` or `stale_keyring` → release the mutex, catch up, and restart at 1 (only
   new pages are sealed and uploaded; step 3 alone is redone when just the keyring moved);
   after `HEAD_CONFLICT_RETRIES`, an admin takes a lease (`POST .../lease`) and retries with
   `lease_id`; a non-admin checkpointer gives up until the next tick.
7. `last` advances when the entry is verified from the server, not on the response. The
   rebased state is persisted (`tree_base`, `tree_overlay` cleared, `batch_log` rows
   `<= c` deleted) in the same commit that verifies the entry.

The checkpoint manifest's key comes from `SEK_e` (`K_ckpt`), so no op carries it and a member
removed before epoch `e` cannot open it (C-22 SI-9).

### C-12.3 Loading a checkpoint (PT-8.6)

`checkpoint::open(K_ckpt(SEK_e), space_id, e, seq, state_hash, object)` where the object is
fetched with `chunks/read {manifest_id, chunks: [{chunk_id: manifest_id}]}` and `e` is the
newest epoch before the entry's index; then `Reader::new(store, keys, params, root, via =
manifest_id, cache)` and `TreeState::from_checkpoint(reader, seq)`. A member without
`SEK_e` (joined later without history) uses the newest checkpoint it can open (C-9.7 case
3); it never replays from genesis, even when the log is retained, because it cannot
decrypt the ops before its first obtainable epoch (C-9.3 step 0).

### C-12.4 Verifying other members' checkpoints (PT-8.5)

`batch_log` keeps every verified record after the current base checkpoint. When a
`checkpoint` entry `C2 = (S2, head2, M2, H2)` signed by another device is verified and
`S2 > base.seq` and `S2 <= space.seq`, and every op in `(base.seq, S2]` is under an epoch
this device can decrypt (always true after C-9.7, since ops below the first obtainable
epoch are never applied; if it is not, `C2` is neither verified nor objected to, only
recorded):

1. `head2 == log_head[S2]` (else `KeyringFork`: a signed entry contradicting the verified
   log).
2. Fold `(base.seq, S2]` from `batch_log` onto the base in a scratch `TreeState`, compare its
   `state_hash` with `H2`; open `M2` and run `checkpoint::verify_incremental` against the
   base reader.
3. Success → rebase onto `C2` (C-11.2). Failure → if this client is a writer, enqueue an
   intent with one `objection` op naming the checkpoint (`plain` per encoding.md: its
   keyring index), add it to `SpaceRecord.objections`, emit `CheckpointObjection`; readers
   only emit the event. Do not rebase.

Entries with `S2 <= base.seq` or `S2 > space.seq` (not yet verified that far; re-checked
when the log reaches `S2`) are handled the same way when possible and otherwise skipped. A
client never objects to a checkpoint it could not fully verify (missing epoch keys, range
behind its base): objections come only from step 2 failing on a range it decrypted
entirely.
On `NOTIFY checkpoint_objection`, or when `GET .../checkpoints` lists objections, emit
`CheckpointObjection` (spec 6.7 "clients MUST report").

A document stop of this device (`DocumentMemory`, `DocumentEngine`) during this replay is
no verdict either. The pull commits the new log records first, and queued edits are still
sent. `flush()` then returns the stop, and the space
appears in `Status::waiting_for_memory` or `Status::document_errors`. The entry is tried
again by the next `flush()` or after `DOCUMENT_RETRY_MS`. Later records do not clear the
warning. `checkpoint_now()` still succeeds if its own entry was already published.

### C-12.5 Trees folded by another build

Two builds can judge the same document update differently. `fsync_document::RULES` numbers
the rules. Raise it with every change that can alter the verdict on a document update, a
document snapshot or the copy made at a history break. The test
`verdicts_change_only_together_with_the_rules` fails if the engine version, a limit or one
of its recorded verdicts changes without that.

Every commit that moves the verified tree writes a `document-rules` row in `meta` with the
rules, `space.seq` and the base checkpoint ID. The tree is current only if all three match.
A missing row, other rules, or a tree moved by a build without this row all mean that it
must be rebuilt. The row is separate because `SpaceRecord` is decoded strictly, so an
older build could no longer open the store if the record had a new field.

After any bootstrap or base replacement, and before new records, signing or sealing:

1. Read `batch_log` after the base. If it holds no document update, snapshot or history
   break, write the row and stop.
2. Fold it onto the same base, and commit the overlay, documents, private copies and row
   together. A failure or crash leaves the previous tree, and the next pull starts over.

The commit also settles `write_conflict` entries of edits that the new tree contains. The
operation IDs of the edit decide, or those noted before a history break copied the content.
Entries of documents outside the live tree stay.

When a base is replaced by a checkpoint that this device did not verify by replay, every
document row on this device is compared with it, whatever the rules. Text that the
replacement lacks becomes a private copy. A comparison that fails keeps a copy and never
stops the replacement.

A document stop during a rebuild is reported and retried like C-12.4, but the old tree
must not be extended. It stays readable, and edits are queued. If the replay lacks an epoch
key, a log record or an object, or finds a damaged one, the device keeps its tree, lists
the space in `Status::history_incomplete`, continues to sync and refuses to write
checkpoints. It tries again after `DOCUMENT_RETRY_MS`, doubling up to 32 times that, or at
once after a new keyring entry, key or base. `checkpoint_now()` always tries.

A missing or unreadable log record can also turn up while checking a new checkpoint,
even when the rules match. This includes records after the checkpoint that the device
needs to replay onto it. The device removes that space’s `document-rules` row, keeps
the old tree and follows the same retry schedule. Restarting the app cannot skip the
check. A database read or write error still reaches the host.

If the server has released the old base, the device has to switch to a retained
checkpoint before it can sync again. A local gap after the replacement can block this
step. The device requests up to 64 records at a time, starting at the gap. It checks
that each record extends the last head and that the page ends at the head this device
already verified for that position. Only then does it repair `batch_log`. This repair
cannot move the verified position or confirm a queued edit. The device keeps the old
tree and the queue if the server has no records to give it. A different chain raises
a fault under C-9.4.

Every commit that moves the tree goes through `log::commit_tree`. If the caller is dropped
while it waits, the next holder of the space mutex reloads `SpaceRecord` and the tree from
the store. This never clears a fault or moves its pinned position (C-9.4).

See [upgrades](../document-checkpoints.md#after-an-upgrade).

---

## C-13 Invitations (spec 7.4, API Invitations)

### C-13.1 Creating (admin)

1. `invite_id` = 16 bytes from `rng::fill`; for `Delivery::SelfDelivered`,
   `I = InviteSecret::generate()` (32 random bytes).
2. `invite` entry body `InviteCreate`: `invite_id`, `email`, `role`, `with_history`,
   `expires = now + expires_in` (default 7 days), and `secret` (C-13.2): the admin wraps
   for self-delivered links, `null` for instance delivery.
3. Store `I` in `invite_secret` (only to show the link again), then `POST /v1/keyring`
   with the entry (C-8.5). The entry can commit without its reply arriving, so `I` is
   stored first. A refused invitation leaves an unused row.
4. `Delivery::Instance`: `POST /v1/spaces/{id}/invites/{invite_id}/send {}` →
   `202`. If sending fails after the signed invitation is saved,
   `Error::InviteNotSent` carries the space ID, invitation ID and cause.
   Call `space.resend_invite(invite_id)` or run `fsync resend <space-id> <invite-id>`
   to send that invitation again. Creating another one would leave two open links.
   With `Delivery::SelfDelivered` the host delivers the link. The server cannot
   send the secret fragment.
5. Link: `<instance origin>/invite/<hex(invite_id)>` and, when self-delivered,
   `#<B64(I)>` (proto `invite::invite_url`). `instance origin` is `SyncConfig.instance`
   without a trailing `/`.

### C-13.2 Invite secret

Owned by crypto.md C-20 (derivation, MAC, wraps) and encoding.md E-6.3/E-11
(`InviteCreate.secret`, `Acceptance`). The forms the client uses:

- `K_inv = KDF(I, "fsync invite mac key v1", "")` (`I.mac_key()`).
- `InviteCreate.secret: [+ MemberWrap] / null`: KEM wraps of `K_inv` (not `I`) to the
  account key of **every person admin and the owner, direct or inherited**, in the keyring
  state at the moment the invite entry is signed (the state after entry `n-1`), sorted by
  `member`: `MemberWrap {key_id, member, key_gen, wrapped: kem_wrap(account_public(key_id,
  key_gen), K_inv, InviteMacKeyToAdmin{space_id, invite_id, member, key_id, key_gen})}`,
  where `account_public(key_id, key_gen)` is the public key of that generation in the
  admin's verified chain (`AccountState::generation_at`, C-8.3), never a keyring body.
  For an inherited admin the account key is the one named in its inherited record. There is
  no `K_invite`, no `fsync invite secret v1` string and no `InviteSecret` box. This
  recipient set is a **writer rule only** (encoding.md E-6.4): no verifier, this client
  included (C-8.2), rejects an entry whose set differs; a left-out admin simply cannot
  complete the invite (C-13.4 step 3).
- `Acceptance.mac = MAC(K_inv, "fsync invite accept v1", Acceptance::mac_input())`,
  where `mac_input()` is proto's `cbor(acceptance \ {mac, sig})`; computed with
  `fsync_crypto::invite::acceptance_mac(&K_inv, &acceptance.mac_input())` and checked
  with `verify_acceptance_mac` (constant time).
- `Acceptance.sig = dsig.sign(Acceptance::SIG_CTX, &[&acceptance.signed_body()])` with
  `SIG_CTX = "fsync invite acceptance v1"`, i.e. over `cbor(acceptance \ {sig})`, which
  includes `mac` when present (encoding.md E-3.2, E-11.2); built with proto's
  `Acceptance::sign(&dsig)` and checked with `Acceptance::verify(&SigPublicKey)`, which do
  exactly this. crypto's `sign`/`verify` prepend the context, so `signing_input()` (test
  vectors only) is never passed to them.

The client calls only these crypto functions and proto methods; it builds no MAC or
signature input itself.

Every admin device present at signing time can complete (spec 7.4 step 4, "an admin
device, when next online", possibly after the inviter left), while the server and
non-admin members cannot learn `K_inv`. An admin added after the invite was signed holds no
wrap and cannot complete it (C-13.4 step 3).

### C-13.3 Accepting (invitee)

1. Parse the link: `invite_id` from the path, optional `I` from the fragment.
2. `GET /v1/invites/{invite_id}` (public) → show namespace, inviter, role, expiry.
3. Ensure an account and a session (C-18.1–18.4). The server enforces that the session's
   verified email equals the invited address (`invite_email_mismatch`).
4. `GET /v1/me/invites` → find `space_id` for `invite_id` (`InvitePublic` lacks it).
5. Account key: the caller's choice. Otherwise, if `GET /v1/me/invites` gives the space as
   plaintext and this device holds the account's plaintext key, that key. Otherwise the
   primary key if this device holds it, else this device's own key. An absent
   `confidentiality` (older server) counts as encrypted.
6. `Acceptance {invite_id, space_id, account_id, account_key_id, mac?, device_id, suite: 1,
   sig}`; `mac` present iff `I` is known, computed first (C-13.2, over `mac_input()`);
   then `sig` with proto's `Acceptance::sign(&dsig)`, i.e.
   `dsig.sign(Acceptance::SIG_CTX, &[&acceptance.signed_body()])` (which covers `mac`).
   `POST /v1/invites/{invite_id}/accept` (CBOR) → `202`.
   If the reply is lost, the same device can retry with the same link and
   account key. The server can confirm the original acceptance even if an
   admin has already completed the grant (S-10.7.3). A different device or
   a different key cannot replace the acceptance this way.
7. Follow the space (C-15.1); when `GET /v1/spaces` lists it (or `NOTIFY space_added`),
   sync it. Until the member entry exists the invitation shows as pending.

### C-13.4 Completing (admin device)

Triggered by `NOTIFY invite_accepted`, by `GET /v1/spaces/{id}/invites` at startup and on each
scheduled space-list refresh for spaces where this client is admin, or by `complete_invite`.

Between refreshes the one-minute retry visits only followed admin spaces with
an open, unexpired invitation in the local keyring. A notification or a scheduled
refresh also checks spaces where the invitation has yet to arrive. A scheduled
refresh runs the minute duties once and restarts the minute timer. If a device
misses both the invitation and its notification, it may wait for the next
space-list refresh (normally within five minutes while online).

1. For each `InviteAdmin` with `status = "accepted"`: decode `acceptance.raw`; it MUST
   match the listed `account_id`, `account_key_id` and the path's `space_id`/`invite_id`;
   the invite entry MUST be in the verified keyring, not cancelled, not expired by the
   local clock.
2. Fetch and pin the invitee's chain (C-6.2). `device_id` MUST be a current device holding
   the current generation of `account_key_id` (stable `key_id`, E-4); verify `sig` with
   `acceptance.verify(&device.dsig_public)`, i.e. `pk.verify(Acceptance::SIG_CTX,
   &[&acceptance.signed_body()], &sig)`. A valid `sig` by a device that held the key but was
   removed since is outdated, not `Tamper`: do not complete, the invitee accepts again
   (S-9.9). A plaintext key for a space whose genesis is E2EE is `Tamper`.
3. If the invite entry has a non-null `secret` (crypto.md C-20 completion rule): find the
   `MemberWrap` whose `member` is this account and whose `(key_id, key_gen)` this device
   holds, and `K_inv = kem_unwrap(akey, wrapped, InviteMacKeyToAdmin{space_id, invite_id,
   member, key_id, key_gen})`.
   - No such wrap, or the unwrap fails (an admin added after the invite was signed, or a
     device without that key generation): this device MUST NOT complete. It leaves the
     invitation for another admin device and raises no event; `invites()` reports it with
     `completable_here: false`, and the host may `cancel_invite` (C-13.5) and invite again.
     `complete_invite(id, confirm = true)` on such an invite fails with `KeyUnavailable`.
   - `K_inv` obtained: `verify_acceptance_mac(&K_inv, &acceptance.mac_input(), mac)`.
     Missing or wrong MAC → do not complete; emit `Tamper` (`ServerResponse`, possible
     substitution) and leave the invitation.
4. Warning (spec 7.4 accepted risk): if `account_created_at` or `account_reset_at` is
   within `NEW_ACCOUNT_WARNING` of now, produce `NewAccountWarning {safety_number}`.
5. Policy `auto_complete_invites`:
   `VerifiedOnly` (default): complete automatically iff step 3 verified a MAC and step 4
   produced no warning; otherwise (instance-delivered, `secret = null`) emit
   `InviteAwaitingConfirmation` and wait for `complete_invite(id, confirm = true)`.
   `Always`: complete unless step 4 warns. `Never`: always wait. No policy overrides step
   3: a secret-bearing invite is completed only with a verified MAC.
6. Build and commit the membership change (C-14.1) for this space and every mounted
   descendant (C-14.5).

### C-13.5 Cancelling

`cancel_invite`: a further `invite` entry with the same `invite_id` and the cancel marker
(encoding.md).

---

## C-14 Membership changes

### C-14.1 Adding a member (invite completion)

Entries, all in one `POST /v1/keyring` with `expect` on every space involved. "With" and
"without history" follow encoding.md E-6.4's classification by `MemberAdd.wraps` alone
(C-8.2; server.md K9): non-empty `wraps` (which MUST include the `sek` wrap of the current
epoch `e*`) is with history, `wraps = []` is history-less; for an invite, `wraps = []` iff
`with_history = false`. The same holds for direct adds without an invite (machines, links).
Every KEM wrap below targets the public key from the member's verified chain (C-8.3), after
the C-8.2 account-key reference check of the record this device builds.

- **With history:** `member` entry `MemberAdd {wraps, record, invite_id}`: record {account,
  role, direct, `key_id = account_key_id`, `key_gen` = its current generation in the
  invitee's chain, `chain_len` = that chain's verified length, `first_epoch = 0`}; `wraps`
  = `KeyWrap {type: "sek", epoch: e*, kem_wrap(pk, SEK_{e*}, EpochKeyToMember{space_id,
  epoch: e*, member, key_id, key_gen})}` plus one `KeyWrap {type: "bridge", epoch: b, ..}`
  per bridge key `B_b` the admin holds (`BridgeKeyToMember{space_id, epoch: b, member,
  key_id, key_gen}`).
- **Without history:** `member` entry {`first_epoch = e*+1`, `wraps = []`}, then an
  `epoch` entry `e*+1` with a fresh SEK, DK carried forward (`dk_wrap` re-wrapped under the
  new `K_meta`), a **new mount key pair** (non-null `mount_public`, `mount_wrap` = the new
  seed; encoding.md E-6.4, E-2.9 item 5: an epoch following a `MemberAdd` without history
  rotates the mount key like a removal epoch, otherwise the new member would unwrap the old
  mount seed from `SEK_{e*+1}` and with it every descendant's `ParentWrap`, spec 4.4),
  `wraps` to every non-inherited member including the new one, `parent_wrap` (if `S` has a
  parent) per the C-8.5 target rule, and a **`HistoryBridge`**: `SEK_{e*}` under a random
  bridge key `B_{e*+1}`, which is KEM-wrapped to exactly the non-inherited members
  (persons, machines, links) with `first_epoch < e*+1`, and, if `S` has a parent, wrapped
  in `HistoryBridge.parent_wrap` to the parent mount key named by epoch `e*`'s
  `parent_wrap` (`BridgeKeyToParentMount`) so inherited members keep the history (spec 4.4,
  encoding.md E-6.3/E-6.4, C-8.5).
- **Mounted descendants**, each `D` (C-14.5), in the same request, entries for a parent
  before those of its children (only for a person or machine member; links are never
  inherited, C-14.6, encoding.md E-6.4, server.md S-9.3.2):
  - with history: a `MemberAdd` with an inherited record (`inherited = true`,
    `first_epoch = 0`, no wraps, no epoch; inherited members read through the mount key,
    spec 7.5);
  - without history: the same inherited `MemberAdd`, **immediately followed by a
    history-break epoch** `e_D+1` of `D`: fresh SEK, DK carried forward, new mount key pair
    (so `D`'s own descendants are covered in turn), `wraps` to `D`'s non-inherited members
    (the new member is inherited in `D` and gets none), `parent_wrap` to the parent's **new**
    mount public (from the parent's break epoch earlier in this request), and a
    `HistoryBridge` whose `wraps` go to `D`'s non-inherited members with
    `first_epoch < e_D+1` and whose `parent_wrap` wraps `B_{e_D+1}` to the parent's
    **previous** mount key (the one named by `D`'s epoch-`e_D` `ParentWrap`, i.e. current
    before the parent's break epoch). Inherited pre-break members recover `D`'s history
    through it (C-8.4 step 3); the new member cannot, since it never holds the parent's
    previous mount seed.
- **After the request commits** (without history only): the obligations are recorded
  durably, **in `S` and in every such `D`**, by the commit that verifies each break epoch
  signed by this device (C-5.3 item 5, table `break_duty`), so a crash between commit and
  verification cannot drop them, and they are resumed on open. The client writes `rewrap`
  intents: one `rewrap` op per head version of every live node (from the verified tree at
  the epoch entry's anchor), FK wrapped under the new epoch, packed into as few batches as
  fit `max_batch_bytes`. These are ordinary log appends (`POST /v1/spaces/{id}/log`,
  C-9.6), never part of a `KeyringAppend` (C-8.5). When a space's rewraps are verified it
  immediately writes a checkpoint of that space in the new epoch (C-12.2, ignoring the
  cadence), so the new member has a root it can open in every space it reads (C-9.7 case 3,
  prolly-tree.md PT-8.8). The current duty includes reissuing live immutable
  blob descriptors and completing the document history transition. Sealed
  event history stays under its previous keys. See client-25.

### C-14.2 Promotion (sharing a node that is not a space root; spec 7.5)

1. Under the parent's mutex: `X` = the node; `members` = the parent's **person and machine**
   members (direct and inherited) at the verified keyring; the parent's links stay on the
   parent and are not copied (links are never inherited: `link_token` maps a bearer to one
   space, server.md S-4.4/S-7.4; C-14.6). `D` = `X` and its live (not deleted) descendants.
   Deleted descendants are not carried into `S'`; their history stays in the parent behind
   the `moved` heads of step 4.
2. Prepare child `S'` entries:
   - genesis (n 0) {namespace = parent's, parent = parent space, `members` = one
     `MemberRecord` per member of step 1 (exactly the parent's current person and machine
     members, no more, no fewer) with `inherited = true` and `first_epoch = 0` (L1,
     encoding.md E-6.2; never copied, since the parent's epoch numbers mean nothing in
     `S'`), and `member`, `kind`, `role`, `key_id`, `key_gen`, `chain_len`, `checkpointer`,
     `byte_limit` and `expires` copied unchanged from the parent's record (the parent's
     owner keeps role `owner`); server.md S-9.3.1 rejects any other member set with
     `invalid_request`, and members of both spaces check it (C-8.2). Min suite, fresh mount
     public}, signed by this device; `space_id'` from it.
     Inherited members appear **only** in `GenesisBody.members`; there are no separate
     `member` entries (encoding.md E-17 #10; server.md S-9.3.1 would reject them as
     "already a member").
   - epoch 0 (n 1) with fresh SEK, STK, DK, mount pair: `wraps` = the genesis members with
     `inherited = false` (none, so `wraps = []`; `EpochBody.wraps` is `[* MemberWrap]`, and
     server.md S-9.3.1 validates the empty list against the empty non-inherited set),
     `parent_wrap` = `{wrapped: SEK_0 to the parent's current mount public
     (EpochKeyToParentMount), mount_public, mount_key_id}`. Every member reads `S'` through
     the parent's mount key.
   - checkpoint (n 2), step 3.
3. Seq-0 checkpoint of `S'` (prolly-tree.md PT-8.7): build with the tree crate's
   `Builder` the tree in which `X` is `S'`'s ROOT record (X's kind and metadata, plus
   `fsync.space.name` = X's name) and the rest of `D` keep their `node_id`s, with
   `parent = ROOT` for X's direct children. The tree carries **structure, names and
   metadata only: no heads**; heads come from the `S'` batches of step 5. Seal pages with
   `S'`'s `DK_0` (`Arc<SpaceChunking>`, C-11.1), seal the `CheckpointRoot` (`seq = 0`,
   `e = 0`, `K_ckpt(SEK_0)`). Upload pages and the root and register their edges (C-12.2
   step 4) **through the parent's paths** (`/v1/spaces/{parent}/chunks/have`,
   `.../reservations`, `.../chunks`, `.../manifests/{id}/edges`), because `S'` does not
   exist on the server until the commit (server.md SI-10/CL-3); the owner is the same, so
   the manifests are the owner's. Checkpoint entry `{seq: 0, head: 0^32, edges_hash
   (`checkpoint::edges(cp).1`), state_hash, manifest_id}` signed by this admin.
4. Parent batches: one `mount` op at `X`'s place (same parent, same name) naming
   `space_id'`, then one `moved` op (destination `space_id'`) for every node in `D`, with
   `parents` = its current heads (empty for a node without versions, e.g. a folder,
   encoding.md E-8.1 `MovedPlain.parents: [* h32]`), then a `tree` delete of `X`. These ops
   may span several parent batches (each ≤ `max_batch_bytes`), consecutive
   `device_seq`s, all signed with the parent's `keyring_len` and `seen = (parent.seq,
   parent.head)`; the `mount` op is in the first and the `tree` delete in the last.
5. `S'` batches: one `version` op per current content head of every node in `D` (a node in
   conflict gets one op per head, so the conflict carries over): `S'` `node_tag`, same
   `manifest_id` and `edges_hash`, `parents = []` (so `version_id = ids::version_id(S'
   node_tag, manifest_id, [])`), payload with the head's name/size/mtime/media type and FK
   re-wrapped as `sym_wrap(K_fk(SEK'_0, node), FK, FileKey{space_id', epoch: 0,
   version_id})`. They are signed by this device with `keyring_len` = the number of `S'`
   entries in the request (3), `seen = (0, HEAD_0)`, `device_seq` 1, 2, ...; split into as
   many batches as `max_batch_bytes` requires. The server accepts the references because
   the manifests are live in the parent, the owner is the same, and the signer is a member
   of both spaces (spec 10.4; server.md `check_manifest_ref`).
6. Commit everything in one `POST /v1/keyring`: entries `[genesis', epoch0',
   checkpoint'(seq 0)]`, batches `[S' batches..., parent batches...]` (all `S'` entries
   apply before any batch and batches commit in array order, server.md S-9.3 steps 6 and 9;
   C-23.5 items 2 and 6), `expect = {parent: head}` only (`S'` does not exist yet and gets no
   `expect` entry, C-8.5). The C-8.5 size limits apply: at most 256 batches and at most
   33,554,432 bytes of encoded `KeyringAppend` (`len(cbor(KeyringAppend))`, computed before
   sending); a subtree that exceeds either fails with `Error::TxTooLarge` before anything
   is sent (prolly-tree.md PT-8.7 step 2).
   `head_conflict` → re-read the parent, redo 3–5 (cheap: unchanged pages are already
   uploaded, PT-3.7; `S'` entries are re-signed only if the checkpoint changed); after
   `HEAD_CONFLICT_RETRIES`, `POST /v1/spaces/{parent}/lease` and retry with `lease_id`
   within its 5 s.

   Before the POST, save a receipt in `space.pending_promotion` with the
   parent sequence, first signed parent batch ID, final device counter and
   original node, mount and child IDs. A definite rejection removes only
   that attempt. More than one timed-out request can target the same head.

   After an interruption, verify the current parent head before signing.
   Never resend the share during ordinary sync. The server tests `expect`
   atomically. The next verified batch settles all attempts at that head.
   If the first batch of a recorded attempt arrives late, reserve its full
   counter range and requeue any displaced local write in the same commit.
   No other batch gains an exception to the collision check. Before the
   first write in a newly discovered mounted space, cover its initial log
   as well as its sequence-zero checkpoint. A user who explicitly retries
   can reuse the verified mount. Inviting a member is a separate operation.
7. Follow `S'`. Then `share` proceeds with C-13.1 on `S'`.

### C-14.3 Removing a member or link (spec 7.7)

One `POST /v1/keyring`, for the space and every mounted descendant (ascending `space_id`
locks): a `member` removal entry (or a run of them), immediately followed by one `epoch`
entry `e+1` with a new SEK, **new DK**, **new mount key pair** (non-null `mount_public`,
C-22 SI-12), the `HistoryWrap` of `SEK_e`, `wraps` to exactly the remaining non-inherited
members and links (current `key_id`/`key_gen`), and, for descendants, `parent_wrap`
`{wrapped, mount_public, mount_key_id}` to the parent's **new** mount public (the parent's
epoch entry is earlier in the same request). Inherited removals are applied to descendants
only by the space where the membership is direct, and not beneath another direct grant of
the member (client-27). Removing a **link** from a space still
rotates that space's mount key and re-keys every descendant as above, but the descendants
get no removal entry (links are never inherited, C-14.6): each gets only its epoch entry
(new SEK, new DK, new mount pair, `HistoryWrap`, `parent_wrap` to the parent's new mount
public). An admin of a child `S'` who is not a
member of its parent can still rotate `S'` alone: its `parent_wrap` targets the newest
`ParentWrap.mount_public` in `S'`'s own keyring (C-8.5 target rule 2; spec 7.5).

### C-14.4 Device revocation (spec 4.2, 13.3)

1. `remove-device(D)` chain entry.
2. For every account key `K` that `D` held at its current generation and that this device
   holds: `rotate-key(K)` with a fresh KEM pair, `generation + 1`, grants to every
   remaining holder, and for recoverable keys a new `wrapped_to_primary` (C-22 SI-11).
   Include recoverable app keys that a removed primary device could read.
   Recheck previous removals too. A device enrolled by the master may be the
   first to receive a grant for a key after the last holder was removed.
   Report only keys affected by the requested removal in
   `RevokeOutcome.unrotated`. The subset in `without_holder` has
   no remaining direct grant. A remaining direct holder rotates an app
   key on sync and saves a duty before it starts so a restart can finish
   updating the affected spaces. A recoverable app waits for the primary
   rotation first. Space listings can signal a new account chain. An app
   holder also checks once a minute when that hint is unavailable. Always
   use the verified chain to decide whether a rotation is due.
   **Primary rotation and `rewraps`** (encoding.md E-5.2, L2 enforced by
   `AccountState::apply` on server and client): when `K` is the primary key, its
   `rotate-key` is appended first and carries `RotateKeyBody.rewraps`, exactly one
   `RecoveryWrap` for every recoverable account key `R` not removed in the verified chain
   (every own key added per C-18.2 step 9 / C-18.3 counts, whether or not `D` held it),
   sorted by `key_id`. For each `R` at its current generation `gen_R`, with `old_pg` the
   primary generation before and `new_pg = old_pg + 1` after the rotation: take the newest
   wrap of `R`'s seed at `gen_R` to the primary in the chain (`R`'s `add-key` or
   `rotate-key` `wrapped_to_primary`, or the latest `RecoveryWrap` for `R`; it targets
   `old_pg`), unwrap it with the old primary seed, `seed_R = kem_unwrap(primary_old,
   wrapped, AccountKeyToPrimary{account_id, key_id: R, generation: gen_R,
   primary_generation: old_pg})`, check `KemKeyPair::from_seed(seed_R)` gives `R`'s chain
   public key at `gen_R`, and re-wrap it: `RecoveryWrap {key_id: R, generation: gen_R,
   wrapped: kem_wrap(new_primary_public, seed_R, AccountKeyToPrimary{account_id, key_id: R,
   generation: gen_R, primary_generation: new_pg})}`. Any non-primary recoverable key
   rotated afterwards in the same revocation wraps its new seed to the new primary
   (`primary_generation = new_pg`). E-5.2 requires one wrap per recoverable key.
   Only the recipient can check what it contains. If a copy fails to open or does
   not match the current public key, use a verified local copy of that generation
   to repair it. If none exists, carry the old bytes forward as an unusable copy
   and report the key in `unrecoverable`. Other keys still rotate. A remaining
   holder can repair the missing copy by rotating the app key.
3. If the primary key rotated: `PUT /v1/me/master-blob` with a new blob for the new
   primary seed (crypto.md C-18.4): `0x01 || 0x01 || account_id || key_id ||
   u32_be(generation) || kem_wrap(master_kem_public, primary_seed,
   AccountKeyToMaster{account_id, key_id, generation})`, where `master_kem_public` is the
   chain's current one (`CreateBody`/`MasterKeyBody.master_kem_public`). Any primary
   holder can do this without the master key (C-22 SI-10), so revocation never replaces
   the master key; replacing it stays the person's choice (spec 4.6,
   `replace_master_key`).
4. For every space whose membership names a rotated key: an `account-key` entry {`key_id`
   (stable), new `key_gen` and `public`, `chain_len` = own chain length after steps 1–2}.
   If this account is admin there, the same request also carries an epoch rotation (new SEK,
   new DK, new mount pair; same entries as C-14.3 without the removal) for the space and
   its descendants. An admin who is not one in every descendant sends the `account-key`
   entry alone and leaves the rotation to the other admins (step 5, client-28).
5. Admin devices that verify another member's `account-key` entry schedule the same epoch
   rotation within 60 s (spec 7.3 "SHOULD rotate the epoch promptly"), once per entry.

### C-14.5 Mounted descendants

The descendants of `S` are the spaces whose genesis names `S` as parent, transitively. The
client learns them from `mount` ops in `S`'s tree and from `SpaceSummary.parent`; it MUST
include every one it knows in a membership change; the server rejects omissions with
`invalid_request` (spec 7.4 step 5), after which the client refreshes `GET /v1/spaces` and
retries once.

### C-14.6 Share links (spec 7.6, read-only)

1. If the node is not a space root: promote it (C-14.2).
2. `secret = LinkSecret::generate()`; `secret.kem_key_pair()`, `secret.bearer()`,
   `link::bearer_hash(&bearer)` (crypto.md C-19, C-26); `link_id =
   ids::link_id(kem_public)` (encoding.md E-4).
3. `POST /v1/keyring`: `member` entry of kind link {`LinkKeys {kem_public, sig_public:
   null, bearer_hash}`, `member = key_id = link_id`, `key_gen = 0`, `chain_len = 0`, role
   reader, history `KeyWrap`s of `SEK_e*` (`EpochKeyToLink{space_id, epoch, link_id}`) and
   every bridge key the admin holds (`BridgeKeyToLink{..}`), addressed to the link KEM
   public}, exactly like a with-history member (C-14.1) **for the space itself only**: no
   inherited copy goes to mounted descendants, and a later promotion below this space does
   not copy the link into the child's genesis (C-14.2). Links are never inherited
   (encoding.md E-6.4, server.md S-9.3.2; `link_token` maps a bearer to exactly one space,
   server.md S-4.4/S-7.4, and the server rejects a genesis link record with
   `inherited = true`). Later epochs of this space wrap to the link like any member
   (spec 7.6).
4. URL: `<instance origin>/link/<hex(space_id)>#<B64(secret)>`.
5. `Sync::open_link`: no account, no session. Requests carry
   `authorization: FSync-Link <B64(bearer)>`. Allowed calls: `GET /v1/spaces/{id}`,
   `.../keyring`, `.../log`, `.../checkpoints`, `POST .../chunks/read`. The link client
   verifies the keyring and log like a member (it fetches writers' chains; if the server
   refuses chain reads to links, C-23.5 item 9), unwraps `SEK` with the link KEM key, and
   exposes read-only listing, node lookup, file reads and
   `LinkSpace::document(node)`. **A link client does not follow
   mounts**. A `mount` node in the linked space is listed but not opened (reading it
   returns `Error::NotFound`), since the link has no access to the child space.
6. Revoking a link is C-14.3 with the link member.

---

## C-15 Sync loop (`Sync::run`)

### C-15.1 Followed spaces

Followed = every space in `GET /v1/spaces` (all pages; `namespace` filter when
`Follow::Namespace`) plus spaces created, joined or reached through mounts locally.
Refreshed at start, every `SPACE_LIST_REFRESH`, and on `NOTIFY space_added`. A space no
longer listed (removed member, deleted space) stops being followed; its local data stays
readable until the host deletes it.

Background refresh requests `partial=true` (server.md S-10.5.2). Retain a
known space named in `unavailable` and fetch its summary separately. An ID
alone never creates a local record or grants access. Continue to the
next page even when the current page has no readable summaries. An
explicit flush and membership operations still require a complete list.

During reconnect and long-poll refresh, defer a space whose catch-up
reports `internal` or `unavailable`. Continue subscribing, polling and
sending edits for the remaining spaces. Retry each deferred space with
its own backoff and respect `retry_after`. At most eight retries can run
in parallel. When a space recovers, subscribe or poll it in the same
session. Account-wide and transport failures still reach the outer loop.

### C-15.2 Realtime mode

1. Ensure a session; connect (C-7.4).
2. Catch up every followed space over HTTP first (C-15.3); then
   `["SUBSCRIBE", id, {spaces: [[space_id, space.seq, max(keyring_n, 0)] ...]}]` (the
   position is what the server records for truncation, API Realtime rules). Subscriptions
   are split into SUBSCRIBE messages of at most 1,000 spaces each, each with its own `id`
   (server.md S-11.4 rejects a larger message all-or-nothing). At most 10,000 spaces are
   subscribed per connection (S-11.4); spaces beyond that (in ascending `space_id` order)
   are long-polled as in C-15.4 while realtime serves the rest. A `REJECT` of one
   SUBSCRIBE affects only its own spaces. On `unavailable`, `rate_limited` or `internal`,
   retry that message from the latest verified positions on the same connection. Keep a
   separate C-17.2 backoff per message and wait at least `retry_after` seconds when present.
   Retry a named space separately. Reset the remaining batch's backoff on
   that split, preserving the server's delay. After two consecutive `internal` errors without
   a matching space ID, divide the request in half to isolate a broken space. Both halves
   inherit the delay. Space retries on a connection are at least 100 ms apart. Other
   subscriptions and the outbox continue. For other rejections, catch the spaces up
   over HTTP, drop any space named by the problem's `space_id` from that message and
   resubscribe the rest.
3. Messages:
   - `KEYRING {space_id, entries}`: verify (C-8.2), commit.
   - `BATCHES {space_id, records}`: verify (C-9.2), commit, emit `SpaceUpdated`.
   - `NOTIFY {kind, ref}`: C-15.5.
   - `LIVE` → validate using the verified space, device, current epoch,
     membership and replay counter (E-12, crypto C-16). Provisional operations
     require a writer and last at most five seconds or until their signed
     sequence commits. Readers can send presence, which expires after six
     seconds. Notify listeners via `LiveChanged`. Discard remote state and the
     outbound queue on disconnect. Persist only counter values in table 27.
   - `PING` → `PONG`; `ACK`/`REJECT` for the client's own requests.
   - Anything that fails to decode: drop the connection and reconnect (not tamper; frames
     carry no signed data beyond what C-9/C-8 verify).
4. Send `["PING", id, null]` every `RT_PING_INTERVAL`; close and reconnect when nothing
   arrived for `RT_DEAD_AFTER`.
5. On disconnect: backoff (C-17.2), reconnect, re-handshake, catch up, re-subscribe from the
   last verified positions.
6. New followed spaces are added with another `SUBSCRIBE` (same 1,000-per-message and
   10,000-per-connection limits; above them, long-poll); dropped ones with `UNSUBSCRIBE`.

### C-15.3 Catch-up of one space over HTTP

1. Read a `SpaceSummary` and run rollback checks (C-8.1 step 3, C-9.4).
   Background catch-up can reuse a freshly listed summary only if the
   space ID, verified sequence, head, keyring index and hash still match
   under the space lock and there is no regional override. Otherwise use
   `GET /v1/spaces/{id}`. Explicit write reconciliation always reads directly.
2. If `keyring_n > pinned`: fetch keyring (C-8.1).
3. If `summary.oldest_seq > space.seq + 1` (and `space.seq < summary.seq`): bootstrap
   (C-9.7). Otherwise `GET .../log?after=<space.seq>&limit=1000` repeatedly until
   `space.seq == summary.seq`; verify each page.
4. `seq_truncated` at any point → C-9.7.

### C-15.4 Long-poll mode

When `use_realtime = false` or `connect_realtime` returns `Unsupported`: per followed space a
loop `GET .../log?after=<space.seq>&limit=1000&wait=25` (timeout 40 s); keyring changes are
detected through batches whose `keyring_len` exceeds the pinned keyring (C-9.2 step 2) and
through the summary check in C-15.3 at each space-list refresh. Notifications are not available;
enrollments and invitations are polled on the space-list refresh.

### C-15.5 Notifications

| `kind` | Action |
| --- | --- |
| `enrollment_requested` | `GET /v1/enrollments` → `EnrollmentRequested` events |
| `invite_received` | `GET /v1/me/invites` → `InviteReceived` |
| `invite_accepted` | `GET /v1/spaces/{space}/invites` for admin spaces → C-13.4 |
| `space_added` | refresh followed spaces; catch up the new one |
| `reset_started` | Read `GET /v1/me`. A new deadline triggers `ResetStarted`. Cancellation restores the previous status (C-18.11). |
| `master_blob_fetched` | `GET /v1/me` → `MasterBlobFetched` (the host should alert the person) |
| `checkpoint_objection` | `GET /v1/spaces/{ref}/checkpoints` → `CheckpointObjection` |

Notifications are hints only; nothing is trusted from them (API Realtime).

### C-15.6 Other periodic work in `run()`

Session refresh (C-7.3); outbox workers (C-16); checkpoint cadence (C-12.1); pending admin
rotations (C-14.4 step 5); invite completion (C-13.4); blob collection (C-5.5); pending
history-break obligations (`break_duty`, C-5.3 item 5), also resumed once at open.

---

## C-16 Outbox (durable offline queue)

### C-16.1 Records

```cddl
Intent = {
  id: uint,                        ; from meta."next_intent", increasing per store
  created_ms: uint,
  label: tstr,                     ; e.g. "put /lib/a.flac"; for UI only
  ops: [+ PlainOp],
  uploads: [* bstr .size 32],      ; manifest_ids whose UploadJob (table 18) must finish first
  state: "queued" / "uploading" / "ready" / "sent" / "blocked",
  blocked: tstr / null,            ; ErrorCode when blocked
  signed: { bytes: bstr, device_seq: uint, keyring_len: uint, epoch: uint } / null,
  attempts: uint,
  pending_bytes: uint,             ; ciphertext bytes still to upload (Status.pending_bytes)
}
PlainOp = {
  kind: tstr,                      ; "tree" "meta" "version" "tombstone" "moved" "rewrap"
                                   ; "mount" "snapshot" "objection"
  node_id: bstr .size 16 / null,   ; null: space-wide op, node_tag = 0^32
  plain: bstr,                     ; proto encoding of the op's plain fields (final)
  body: bstr,                      ; proto encoding of the payload; for version/rewrap without
                                   ; the wrapped FK, which is added at signing (C-9.5 step 2)
  fk: bstr .size 32 / null,        ; version/rewrap only
}
UploadJob = {
  manifest_id: bstr .size 32,
  locality: bstr .size 32,
  chunks: [* [bstr .size 32, uint]],   ; (chunk_id, ciphertext length), upload order
  edges: [* bstr .size 32],
  edges_hash: bstr .size 32,
  uploaded: uint,                       ; number of leading `chunks` known staged or held
  edges_done: bool,
}
```

### C-16.2 Lifecycle

`queued → uploading → ready → sent → (deleted on verification)`, with `blocked` reachable
from `uploading` and `sent`. `signed` is set on the transition `ready → sent` (C-9.5 step
6). After a restart, `sent` intents are resent with the identical bytes.

### C-16.3 Ordering

One worker per space; intents are processed strictly in `id` order; at most one intent per
space is `sent` and unverified at a time (the next one is signed only after the previous is
seen in the log, so `device_seq` gaps cannot occur). Uploads of the next intent may proceed
while the previous is `sent`. Spaces run independently.

### C-16.4 Blocking

`quota_exceeded`, `not_writer`, `VersionGone`-class `missing_chunk`, and errors from
C-17 marked "block" put the intent in `blocked`, emit `WriteBlocked`, and stop the space's
queue (later intents may depend on it). `quota_exceeded` intents are retried automatically
every 15 min and on `Sync::retry_blocked()`.

### C-16.5 Cancelling

`Space::cancel_pending(id)` is allowed for intents not `sent`, or `sent` and then
definitively rejected. It deletes the intent, its `UploadJob`s and local version records in
one commit, rebuilds the overlay and deletes the `Pending` blobs. Cancelling intent `i`
does not cancel later intents; their ops apply to the tree as it stands (tree ops on missing
nodes have no effect, spec 7.1).

---

## C-17 Errors and retries

### C-17.1 Outcome-unknown rule

A transport error, a timeout, or an HTTP 5xx on a request that changes server state means the
outcome is unknown. The client repeats the **same bytes** after backoff: batches and
chunk uploads and edge slices are idempotent by content (API Conventions); creating POSTs
carry an `idempotency-key` (C-17.3); keyring appends are detected by re-reading the keyring
(if the entries are there, the request committed).

### C-17.2 Backoff

`delay = min(BACKOFF_CAP, BACKOFF_BASE * 2^attempt) * (0.5 + 0.5 * r)`, `r` uniform in
`[0, 1)` from `rng::u32() / 2^32`; `attempt` resets after a success. `Retry-After` /
`retry_after` when present replaces the computed delay.

While disconnected, the running client keeps the same reconnect timer across
outbox and presence notifications. An editor can save many times during one
outage. Both transports drain the durable outbox when they reconnect. A change
to account state or followed spaces can wake the loop early. A foreground
`Sync::flush` that reaches the server while offline also wakes the realtime
loop once, so the user can reconnect without waiting for the old delay.

### C-17.3 Idempotency keys

`POST /v1/accounts`, `POST /v1/spaces`, `POST .../reservations`, `POST /v1/enrollments`,
`POST /v1/invites/{id}/accept`: `idempotency-key` = hex of 16 bytes from `rng::fill`,
generated once per logical operation and persisted with it when the operation is durable
(outbox, pending signup).

### C-17.4 Table

| Code | Where | Client action |
| --- | --- | --- |
| `unauthorized` | any session call | new session, retry once; again → `Error::Server` |
| `signin_required` | session open | `id_token(true)`, retry once |
| `stale_keyring` | log append | fetch keyring, re-sign (C-9.5), resend; after `STALE_KEYRING_RETRIES` backoff |
| `stale_keyring` | keyring append | fetch keyring, rebuild entries, retry |
| `bad_device_seq` | log append | fetch log to head; if the batch is in the verified log → committed; else if `problem.seq >= signed.device_seq` → local store behind: `space.device_seq = problem.seq`, re-sign; else (`problem.seq < signed.device_seq - 1`) → `Tamper(DeviceSeq)` |
| `head_conflict` | keyring append | fetch keyring + log, rebuild, retry; after `HEAD_CONFLICT_RETRIES` lease (admins) |
| `lease_held` | any append | sleep `retry_after` (default 1 s), resend same bytes |
| `wrong_region` | any space call | store `problem.api` as `SpaceRecord.api`, repeat against it; that space uses long-poll |
| `quota_exceeded` | reservation, append | block (C-16.4); `Error::QuotaExceeded` to direct callers |
| `reservation_exceeded` | chunk upload | re-reserve exactly `Σ len(ciphertext)` of the unstaged rest, resend |
| `bad_chunk_id` | chunk upload | local blob corrupt: re-read; if the blob hashes wrong, block with `Protocol` |
| `missing_chunk` | edges | reset `uploaded = 0`, redo have/upload (max 3), else block |
| `missing_chunk` | log append | if the intent has uploads: as above; else (restore/rewrap of a removed manifest) drop with `VersionGone` |
| `batch_too_large` | append | block (`TxTooLarge`) |
| `seq_truncated` | log read | bootstrap (C-9.7) |
| `not_member`, `key_not_held`, `not_writer`, `not_admin` | any | refresh keyring; if confirmed, block / stop following |
| `invite_used`, `invite_expired`, `invite_email_mismatch` | accept/send | return to caller |
| `chain_conflict` | chain append | C-6.4 |
| `suite_rejected` | any | refetch discovery; return to caller |
| `rate_limited` | `GET` with share link authorization, `chunks/read`, `chunks/read-batch`, `references/fetch` | retry the same request at most twice, using C-17.2 for each wait. Return the original error if the requested wait exceeds 10 s. Keep a batch together even on the last refusal. |
| `rate_limited` | other calls | honor `Retry-After` before retrying. A direct call can return the problem to its caller to schedule the retry. |
| `internal`, `unavailable` | any (proto `ErrorCode::{Internal, Unavailable}`, server.md S-7.9) | outcome unknown (C-17.1): backoff (C-17.2, `retry_after` when present), resend the same bytes |
| `not_found` | reads | `Error::NotFound` / `VersionGone` (C-10.4) |
| `invalid_request` | any | return to caller (bug or limit); never retried |

---

## C-18 Flows

Each flow lists the calls in order. "Verify" means the procedures of C-6, C-8, C-9; nothing
returned by the server is used before it is verified.

### C-18.1 First sign-in (account creation, spec 4.6, 14.2)

1. `GET {instance}/.well-known/fsync.json`; require `"1" ∈ versions`, suite 1 in
   `suites`; store in `meta."instance"`.
2. `id_token(false)`.
3. Generate device keys (`DeviceKeys::generate()`, C-6.1: derived `device_id`), the
   primary account key pair (`KemKeyPair::generate()`, `key_id =
   fsync_proto::ids::key_id(public)` of this generation-0 public key including the
   suite byte, encoding.md E-4), and the master key; derive its signing pair and its KEM
   pair (C-6.8).
4. Build chain entry 0 `create` {device: {device_id, dkem_public, dsig_public, label};
   primary: {key_id, public}; machine_owner: null; master_public; master_kem_public},
   `account_id = 0^32`, `n = 0`, `prev = 0^32`, `signer = device_id`, `suite = 1`, signed
   by DSig. Compute `account_id = ids::account_id(&entry0)`.
5. `master_blob` = crypto.md C-18.4 blob for `(account_id, key_id, generation 0)`:
   `kem_wrap(master_kem_public, primary_seed, AccountKeyToMaster{..})` behind the clear
   header (`fsync_crypto::master::seal_blob`).
6. Commit secret `"pending-signup"` {device keys, primary private, master text, entry 0,
   blob, idempotency key}. (A crash after step 7 resumes from here.)
7. `POST /v1/accounts {id_token, entry: B64(entry0), master_blob: B64}`.
   - `200 {account_id}`: MUST equal the computed one (`Tamper(ServerResponse)` otherwise).
   - `invalid_request` with extension member `account_id` (C-23.5 item 4): identity already
     bound → delete pending signup → `SignUpOutcome::AccountExists`.
8. One commit: identity {state "unconfirmed"}, `chain`/`chain_pin` for entry 0, secrets
   (device, `akey` primary gen 0 — generation per crypto/encoding, `master-pending`),
   delete `pending-signup`.
9. Open a session (C-7.1); `GET /v1/me` (check `account_id`; store `email`).
10. Return `Created`; the host runs the ceremony (C-6.8). Then `AccountStatus::Ready`.

### C-18.2 Second device, approved by an existing device (spec 4.2, 13.3 pair)

New device N:
1. Discovery, `id_token`, generate device keys.
2. `POST /v1/enrollments {id_token, device_id, dkem_public, dsig_public, client_id,
   namespace, requested_key, device_label}` → `{enrollment_id, code, expires_at,
   account_id}` (`account_id` additive, C-23.5 item 4). Persist `meta."enrollment"`.
3. Show `code` and the fingerprint (C-6.5).
4. Every `ENROLLMENT_POLL`: `GET /v1/enrollments/{enrollment_id}` with header
   `fsync-id-token`. `declined`/expired → done.

Existing device E (holds the primary key):
5. `NOTIFY enrollment_requested` (or refresh) → `GET /v1/enrollments` → pending requests
   with fingerprints computed locally.
6. Preselection (spec 4.2): `GET /v1/namespaces/{request.namespace}`; preselect `Primary`
   iff `requested_key = "primary"`, `info.trusted`, and `info.manifest.key = "primary"`;
   else `Own`. The host MUST show the choice.
7. Check that `request.device_id == ids::device_id(dsig_public, dkem_public)` (else
   decline: the request is malformed). `approve(id, Primary)`: `enroll-device` {device:
   {device_id, keys, label}, client_id, grants: [(primary key_id, generation,
   kem_wrap(N.dkem_public, primary_seed, AccountKeyToDevice{..}))]}, signed by E;
   `POST /v1/accounts/{A}/chain`. `approve(id, Own)`: the same with `grants = []`.
   `decline(id)`: `DELETE /v1/enrollments/{id}`.

New device N again:
8. On `approved`: `GET /v1/accounts/{A}/chain` (ID token, C-23.5 item 5), verify from entry
   0 (`account_id` authenticates it), pin, find its `enroll-device` entry, unwrap grants.
9. Open a session. If grants were empty: create its own key — `add-key` {key_id =
   `ids::key_id(public)`, public, label = client_id, recoverable = true,
   wrapped_to_primary = `kem_wrap(primary public, own_seed, AccountKeyToPrimary{account_id,
   key_id, generation: 0, primary_generation})`, grants: [(N, `kem_wrap(N.dkem_public,
   own_seed, AccountKeyToDevice{..})`)]} via `POST .../chain`.
10. `GET /v1/me`; follow spaces (C-15.1).

### C-18.3 Self-enrollment with a key of its own

1. Discovery, `id_token`; `account_id` from `SignUpOutcome::AccountExists` or the host.
2. `GET /v1/accounts/{A}/chain` with `fsync-id-token` (C-23.5 item 5); verify, pin.
3. `enroll-device` with `grants = []`, signed by the new device:
   `POST /v1/accounts/{A}/chain` with `fsync-id-token`.
4. `add-key` (own key, recoverable, as C-18.2 step 9), same header.
5. Open a session. The device opens only spaces wrapped to its own key.

### C-18.4 Recovery with the master key (spec 4.6)

1. Discovery, `id_token`; `MasterKey::parse` (checksum); derive the master signing pair and
   KEM pair (C-6.8).
2. `POST /v1/recovery/master-blob {id_token}` → `{blob, updated_at, account_id}` (the
   server notifies the other devices).
3. `GET /v1/accounts/{A}/chain` (ID token); verify; the chain's current `master_public` and
   `master_kem_public` MUST equal the derived ones (else `InvalidArgument("wrong master
   key")`, nothing written).
4. Open the blob (`master::open_blob`): check its clear `account_id`, `key_id`,
   `generation` against the chain (the primary key and its current generation), unwrap the
   seed with the master KEM pair (`AccountKeyToMaster{account_id, key_id, generation}`),
   derive `KemKeyPair::from_seed(seed)` and require its public key to equal the chain's
   public key for `(key_id, generation)` (crypto.md C-18.4).
5. Generate device keys and sign `enroll-device` with the master signing key.
   Grant the new device the primary key and each recoverable app key that passed
   the check in C-6.3. Send the entry to `POST .../chain` with the ID token.
6. Open a session. Return `Recovery { other_devices, unrecoverable }`. Warn the
   user before removing any device marked `recovery_unavailable`. It may hold
   the last usable copy of an app key.
7. `Recovery::complete(remove)` (MUST, spec 4.6): for each removed device C-14.4 steps 1–2;
   primary rotated → new primary, with `RotateKeyBody.rewraps` built exactly as in C-14.4
   step 2 (one `RecoveryWrap` per non-removed recoverable key, unwrapped with the recovered
   old primary seed and re-wrapped to the new primary public key, sorted by `key_id`); then
   a new master key: `master-key` {new
   `master_public`, new `master_kem_public`} chain entry and `PUT /v1/me/master-blob` (new
   primary seed wrapped to the new `master_kem_public`, C-14.4 step 3);
   then C-14.4 step 4 for every space. Returns the new ceremony.

### C-18.5 Create a space (API `POST /v1/spaces`)

1. `SEK_0, STK, DK_0` = `generate()` each (32 random bytes); mount pair =
   `KemKeyPair::from_seed(seed)` with a fresh random seed.
2. Genesis (n 0, `space_id` field per C-22 SI-3, `log_seq 0`, `log_head 0^32`): namespace,
   `members` = [the owner's `MemberRecord`: role `owner`, key = primary key if held else
   this device's own key (`key_id`, `key_gen`), `chain_len` = own pinned chain length,
   `inherited = false`, `first_epoch = 0`, `checkpointer = true`], min suite 1, mount
   public, parent null. Sign. `space_id = ids::space_id(&genesis)`.
3. Epoch 0 (n 1, `prev = hash(genesis)`): `wraps` = [`SEK_0` to the owner key,
   `EpochKeyToMember`], no history, no parent wrap, `stk_wrap`/`dk_wrap`/`mount_wrap`
   (73-byte `SymWrap`s under `K_meta`, C-8.4).
4. One commit: `SpaceRecord` {keyring_n −1, seq 0, head 0, base_seq 0, followed}, SEK_0 in
   `epoch_key`.
5. `POST /v1/spaces` (CBOR `[genesis, epoch0]`, `idempotency-key`) → `{space_id}`; MUST equal
   the computed one.
6. Fetch and verify the keyring (2 entries) like any other.
7. Enqueue an intent with one `meta` op: root `fsync.space.name = name`; cache in
   `space_name`. Follow the space (`SUBSCRIBE`).

### C-18.6 Write a file

1. `Space::put` (C-10.1): local chunking, intent, overlay; returns.
2. Outbox worker (C-10.2): `chunks/have`, `reservations`, `PUT chunks`, `edges`.
3. Sign (C-9.5) and `POST .../log` (C-9.6).
4. The batch arrives (realtime push or the fetch triggered by the response), is verified
   (C-9.2), the intent is deleted, `WriteCommitted` emitted.

### C-18.7 Read it on another device

1. That device follows the space: `GET /v1/spaces` → `GET /v1/spaces/{id}` →
   `GET .../keyring` (verify; signer chains fetched via `GET /v1/accounts/{A}/chain`) →
   `GET .../log?after=…` (verify each batch: chains of writers, roles, anchors) →
   ops applied to its tree. (Or realtime `SUBSCRIBE` backlog.)
2. `space.node(path)` resolves in the overlay; `read` follows C-10.4: `chunks/read` for the
   manifest, `edges_hash` check, `chunks/read` for data chunks, segment tags checked.

### C-18.8 Invite, accept, complete (spec 7.4)

1. Alice: `space.share("/", {to_email: "bob@…", role: Writer, with_history: true,
   delivery: SelfDelivered})` → C-13.1 (`POST /v1/keyring`); link with `#secret`.
2. Bob: sign-up or sign-in → `inspect_invite(link)` (`GET /v1/invites/{id}`) →
   `accept_invite(link)` (`GET /v1/me/invites`, `POST /v1/invites/{id}/accept`).
3. Alice's device: `NOTIFY invite_accepted` → `GET /v1/spaces/{id}/invites` → C-13.4 →
   `POST /v1/keyring` (member entry with history wraps).
4. Bob: `NOTIFY space_added` → follow; keyring verify; unwrap `SEK` via the member entry wrap;
   read and write like any member.
5. Instance delivery differs in 1 (`POST .../invites/{id}/send`) and 3 (no MAC; the
   default policy waits for `complete_invite(id, true)` after showing the safety number).

### C-18.9 Revoke

- Member: `space.remove_member(bob)` → C-14.3 (one `POST /v1/keyring` for the space and its
  descendants). Bob's client: the space disappears from `GET /v1/spaces`; it keeps what it
  had (spec 7.7).
- Device: `devices().revoke(d)` → C-14.4.

### C-18.10 Checkpoint

C-12.1 condition → C-12.2 (`chunks/have`, `reservations`, `PUT chunks`, `edges`,
`POST /v1/keyring` with the checkpoint entry) → verified from the server
→ other members compare (C-12.4) → server may truncate after the window → new or stale
devices bootstrap (C-9.7) via `GET .../checkpoints`.

### C-18.11 Reset (spec 14.2)

`recovery().start_reset()` → `POST /v1/me/reset {id_token}` → `ResetInfo`. Any
primary-key holder: `cancel_reset()` → `DELETE /v1/me/reset`. After `effective_at`, the old
account's sessions fail (`unauthorized` → C-7.1 handling → `NoAccount`); `sign_up` creates
the new account.

**Evidence.** Wiping cannot be undone, so the device needs the server's explicit answer:
its own chain is `unauthorized` with kind `account_reset`. The known date and the local
clock are never evidence. Another device may have cancelled the reset, and a suspended
account, ended sessions or an outage give the same plain `unauthorized`. The kind also
clears a device that restarted or was offline and never learned the date.

**The remembered date** is available in `Status::reset_at_ms`. The account view
reports `AccountStatus::Reset` while a reset is pending. Use `Sync::device_status()`
for enrollment decisions. An enrolled device can keep syncing and a primary holder
can cancel the reset. The client keeps the date in memory. When the server confirms
a new deadline in the reply to `start_reset()` or `GET /v1/me`, the client emits
`StatusChanged` followed by `ResetStarted`. Reading the same pending deadline again
does not repeat the alert. Cancellation clears the date and emits `StatusChanged`.
If two responses overlap and disagree, the client checks the account again.

Check on every connection. After a restart the client has forgotten the date,
so it alerts the user again if a reset is still pending. While long polling,
while a date is known or after a failed check, check again at each periodic
space-list refresh. Long polling carries no reset notices.

A live connection can also miss a notice without closing. When no date is
known, check at the first space-list refresh after an hour has passed since
the last successful check on this connection. A failed check leaves the
date alone and sync can continue.

**Mixed versions.**

- An older server never sends the kind. After a real reset the device then locks with
  `DeviceVerificationRequired` and keeps its keys. It goes to `NoAccount` once the server is
  updated.
- An older client ignores the kind and the notification of a cancellation. It still
  wipes after the remembered date, as before. Only updating or restarting it helps.

---

## C-19 `fsync-client-native`

### C-19.1 `ReqwestTransport`

```rust
pub struct ReqwestTransport { client: reqwest::Client }
impl ReqwestTransport { pub fn new() -> Result<Self, NativeError>; }  // connect timeout 10 s,
                                                                       // redirect policy none
impl Transport for ReqwestTransport { type Realtime = WsConnection; /* ... */ }
```

- Per-request timeout from `HttpRequest.timeout_ms`.
- Error mapping: connect error → `Unavailable`; timeout → `Timeout`; any other reqwest
  error → `Broken`. Response header names lowercased.
- Works with `http://` (tests) and `https://` (rustls, aws-lc-rs provider, platform
  verifier).

### C-19.2 `WsConnection` (tokio-tungstenite)

- `connect_async` with request header `Sec-WebSocket-Protocol: fsync.v1`; the response
  MUST echo it (else `Broken`).
- Split into sink and stream, each behind a `tokio::sync::Mutex`. `send` writes
  `Message::Binary`. `recv` skips WebSocket-level Ping/Pong (tungstenite answers pings),
  returns `Ok(None)` on Close, `Broken` on a Text message.

### C-19.3 `FileStore`

Directory layout under the host's data directory:

```
LOCK                      exclusive File::try_lock while in use (else StoreError::Locked)
kv.log                    KV log (below)
kv.log.tmp                compaction output (deleted at open if present)
blobs/c/<hh>/<hex id>     BlobKind::Cache    (<hh> = first two hex digits of the id)
blobs/p/<hh>/<hex id>     BlobKind::Pending
blobs/t/<hh>/<hex id>     BlobKind::Page
blobs/o/<hh>/<hex id>     BlobKind::Pinned
blobs/tmp/<random hex>    blob writes in progress (deleted at open)
```

The store shares its lock with blocking blob writes. These can finish after
the caller cancels a write and drops the store. The last owner explicitly
releases the lock so an unrelated child process that inherited a copy of
the file handle cannot delay reopening the store.

`kv.log` format:

```
file   = magic records*
magic  = "FSKVLOG1"                                  ; 8 bytes
record = u32le(len(payload)) || payload || check     ; check = first 16 bytes of
         H(LOCAL_RECORD; payload)
payload = deterministic CBOR [* [table: uint, key: bstr, value: bstr / null]]
          ; one record per commit; null value = delete; DeleteRange is expanded into
          ; explicit deletes at commit time
```

- Open: verify the magic; replay records into a `BTreeMap<(u8, Vec<u8>), Vec<u8>>`. At the
  first record that is truncated or whose `check` fails, truncate the file to that offset
  (a torn final write) and continue. A bad magic is `Corrupt`.
- Commit: append one record, `File::sync_data`, then apply to the map. Returns after
  `sync_data`.
- Compaction when `file_len > 64 MiB` and `file_len > 2 × live_bytes`: write `kv.log.tmp`
  (magic + records of at most 4 MiB payload holding all live pairs), `sync_all`, rename onto
  `kv.log`, fsync the directory (unix), reopen for append.
- Blobs: write `blobs/tmp/<random>`, `sync_data`, rename to the final path (skip if it
  exists), fsync the parent directory (unix). `blob_delete` ignores `NotFound`.
- Files are created with mode 0600 and directories 0700 on unix.
- I/O is synchronous inside the async methods (single small writes; acceptable on a
  current-thread runtime).

### C-19.4 `NativeClock`

`now_unix_ms` from `SystemTime::now()`; `sleep_ms` = `tokio::time::sleep`.

### C-19.5 `NativeHandle`

```rust
pub struct NativeHandle { tx: tokio::sync::mpsc::UnboundedSender<Job> }   // Send + Sync + Clone
type Job = Box<dyn FnOnce(Sync) -> LocalBoxFuture<'static, ()> + Send>;
impl NativeHandle {
    /// Spawns an OS thread with a current_thread runtime + LocalSet, opens Sync with
    /// ReqwestTransport, FileStore(data_dir), NativeClock, spawns sync.run().
    pub fn start(config: SyncConfig, data_dir: PathBuf,
                 id_tokens: Box<dyn IdTokenSourceSend>) -> Result<NativeHandle, NativeError>;
    /// Runs `f` on the client thread and returns its result.
    pub async fn call<R: Send + 'static>(&self,
        f: impl FnOnce(Sync) -> LocalBoxFuture<'static, R> + Send + 'static) -> Result<R, NativeError>;
    pub fn shutdown(self);
}
```

### C-19.6 Native CLI

Binary `fsync` in `fsync-client-native` (`src/bin/fsync.rs`): `signup`, `enroll`,
`approve`, `put <local> <path>`, `get <path> <local>`, `ls <path>`, `share <path> <email>`,
`accept <link>`, `status`. ID tokens come from the dev issuer (`--dev-email`).

---

## C-20 E2E test plan (`fsync-e2e`)

### C-20.1 Harness

```rust
pub struct TestEnv { pub server: fsync_server::testing::TestServer }
impl TestEnv {
    pub async fn start(opts: fsync_server::testing::TestOptions) -> TestEnv;
    /// A client Clock sharing the server's offset, plus a fixed extra skew (0 by default).
    pub fn clock(&self, skew_ms: i64) -> TestClock;
    pub fn person(&self, email: &str) -> Person;                     // dev OIDC identity
    pub async fn device(&self, p: &Person, label: &str, opts: DeviceOpts) -> TestDevice;
}
pub struct TestDevice {
    pub sync: Sync, pub dir: tempfile::TempDir,
    pub net: TamperHandle,      // C-20.2: rules, offline switch, call log
}
impl TestDevice {
    pub async fn restart(self) -> TestDevice;                         // drop Sync, reopen FileStore
    pub fn calls(&self) -> Vec<(Method, &'static str /* path template */)>;
}
```

- Each test: `#[tokio::test(flavor = "current_thread")]` running inside a `LocalSet`;
  `sync.run()` spawned with `spawn_local`. Waits use `Sync::flush()` and
  `wait_event(predicate, real_timeout = 20 s)`.
- Time: the server's `TestServer.clock: Arc<OffsetClock>` (server.md S-16: system time plus
  an atomic offset, `advance(d)`, implements the server `Clock`) is the single source.
  `TestClock { server: Arc<OffsetClock>, skew_ms: i64 }` implements the client `Clock`:
  `now_unix_ms = server.now_ms() + skew_ms`, `sleep_ms` = `tokio::time::sleep` in real
  time. `env.server.clock.advance(d)` therefore moves the server and every client together;
  advancing never wakes sleepers, so tests call `flush()` after advancing. The server sets
  the HTTP `Date` header from its `Clock`, so the client's skew correction (C-7.2) and the
  server's 60 s MAC window agree before and after `advance`. E-02's skewed device uses
  `env.clock(5 * 60_000)`.
- Server: real `fsync-server` started with `TestServer::start(TestOptions)` on
  `127.0.0.1:0`, SQLite + local files in a tempdir, dev OIDC issuer, `allow_http = true` on
  clients. Test API exactly as server.md S-16 defines it (C-23.5 item 8):
  `issue_id_token(email)`, `run_maintenance_once()`, `set_account_quota(account, bytes)`,
  `set_namespace_policy(ns, manifest_json)` (retention, quota and metering are written as
  the namespace manifest JSON), `blob_count()`.
- Path templates for the call log are matched by the harness (`/v1/spaces/{space_id}/log`
  etc.).

### C-20.2 Transport wrappers

`TamperTransport<T: Transport>` (in `fsync-e2e/src/net.rs`) wraps `ReqwestTransport`:

- **Call log:** records `(method, template)` of every HTTP request and `"GET /v1/realtime"`
  on connect.
- **Offline switch:** `set_offline(true)` fails every request with `Unavailable` and closes
  realtime connections.
- **Rules:** `on_http(matcher, FnMut(&HttpRequest, &mut HttpResponse) -> Action)`,
  `on_rt_in(FnMut(&mut Vec<u8>) -> Action)`, `on_rt_out(...)`; `Action::{Keep, Drop
  /* the caller sees Broken after the server processed the request */, Done}`.
- **Helpers:** `mutate_log_records(resp, |&mut Vec<LogRecord>|)` decodes the CBOR
  sequence, lets the test edit records, then **re-chains the heads**
  (`head_k = log::next_head(head_{k-1}, batch_id(batch_k))` from the first record's true
  predecessor),
  as a malicious server would, and re-encodes; `mutate_keyring_entries`,
  `mutate_chain_entries`, `mutate_rt_batches` likewise; `rebuild_merkle_and_keep_sig`
  for op edits.
- Tamper tests run with `use_realtime = false` (HTTP rules only), except T-01b.

### C-20.3 Scenarios

Each line is one `#[tokio::test]`. "Covers" lists API calls first exercised there (the full
matrix is C-20.5).

| Id | Test | Steps and assertions | Covers |
| --- | --- | --- | --- |
| E-01 | `signup_first_device` | sign_up; ceremony; ops before confirm → `MasterKeyNotConfirmed`; confirm with wrong group fails, right passes; `account_id` = hash of entry 0; `me()` | discovery, `POST /v1/sessions`, `.../prove`, `POST /v1/accounts`, `GET /v1/me` |
| E-02 | `session_lifecycle` | `sign_out` → next call opens a new session; advance 61 min → refresh before expiry; request with skewed client clock (+5 min) succeeds via Date offset | `DELETE /v1/sessions/current` |
| E-03 | `second_device_primary` | N `request_enrollment(Primary)`; E `pending()` shows same code and identical fingerprint; preselect = Own (namespace not trusted); approve Primary; N `await_enrollment`; N reads E's file | `POST /v1/enrollments`, `GET /v1/enrollments`, `GET .../{id}`, `GET`/`POST .../chain` |
| E-04 | `second_device_own_and_decline` | N2 approved Own → `add-key`; `spaces()` on N2 excludes primary spaces; N2's own space works; N3 declined → `Declined` | `DELETE /v1/enrollments/{id}` |
| E-05 | `self_enroll_own_key` | AccountExists → `self_enroll`; chain shows enroll + add-key signed by N; N writes in its own space | chain with ID token |
| E-06 | `recovery_with_master_key` | D1 writes; D2 `recover(master)`; old device gets `NOTIFY master_blob_fetched`; `complete([D1])`; D1 → `NoAccount`; D2 reads old file and writes; new master works on D3, old master rejected | `POST /v1/recovery/master-blob`, `PUT /v1/me/master-blob` |
| E-07 | `reset_cancel_and_effect`, `cancelled_reset_keeps_other_devices` | `start_reset` → `ResetStarted` on D1; `cancel_reset`; reset again; advance 7 days; `sign_up` creates a new account; old device `NoAccount` | `POST`/`DELETE /v1/me/reset` |
| E-08 | `namespaces_and_usage_dedup` | unknown namespace → defaults; configured one → effective values; put the same 3 MiB twice → second `PUT chunks` uploads only the manifest; `usage().account.used` = Σ unique chunk bytes | `GET /v1/namespaces/{ns}`, `GET /v1/me/usage`, `POST .../chunks/have` |
| E-09 | `create_and_find_space` | `create_space("music")`; computed `space_id` equals response; 2 keyring entries verified; D2 `space("music")` returns the same space | `POST /v1/spaces`, `GET /v1/spaces`, `GET /v1/spaces/{id}`, `GET .../keyring` |
| E-10 | `put_read_roundtrip` | 1 KiB (inline), 3 MiB, 64 MiB with meta; D2 reads all; range read of 100 B at 1 MiB fetches segments only; metadata visible | reservations, `PUT chunks`, edges, `POST`/`GET .../log`, `chunks/read` |
| E-11 | `offline_queue_restart_and_lost_ack` | offline: 3 puts + meta; restart; online → committed in order, `device_seq` contiguous; drop the response of one `POST .../log` → identical resend → one batch in the log | — |
| E-12 | `invite_self_delivered_and_instance` | C-18.8 for Bob (auto-complete via MAC) and Carol (instance email, `InviteAwaitingConfirmation`, then confirm); both read history | `POST /v1/keyring`, `.../invites/{id}/send`, `GET /v1/invites/{id}`, accept, `GET .../invites`, `GET /v1/me/invites` |
| E-13 | `invite_without_history_new_account` | Dave (account < 30 days) without history → warning with safety number; rewraps; Dave reads heads, `at(old)` → `KeyUnavailable`; Dave writes; admin `usage()` shows Dave's bytes. Variant with a mounted child `S'` (promoted earlier) holding pre-grant versions: the request carries Dave's inherited add plus a break epoch of `S'` (new mount key in both spaces, C-14.1); rewraps and a post-break checkpoint appear in `S'` too; Dave reads `S'` heads but `at(old)` in `S'` → `KeyUnavailable`; Bob (pre-grant, inherited in `S'`) still reads old versions of `S'` through `HistoryBridge.parent_wrap` | `GET /v1/spaces/{id}/usage` |
| E-14 | `invite_substitution_detected` | rule replaces `acceptance.raw` and account fields with Mallory's `debug_build_acceptance` (no MAC) → Alice does not complete, `Tamper(ServerResponse)`; Bob's genuine acceptance later completes | — |
| E-15 | `realtime_raw_protocol` | `RawRealtime`: bad PROVE mac → closed; good → WELCOME; SUBSCRIBE → KEYRING + BATCHES backlog; APPEND → ACK; KEYRING_APPEND (invite entry) → ACK; LIVE relayed byte-identical to a second connection and absent from `GET .../log`; UNSUBSCRIBE stops pushes; PING → PONG | `GET /v1/realtime` |
| E-16 | `promotion_with_lease` | `/projects/x` with files; D2 appends to the parent in a loop; `share("/projects/x", bob)` → head_conflict ×3 → lease; D2 sees `lease_held` and retries; promotion completes; Bob sees only S'; Alice writes under `/projects/x` into S'; all D2 writes present | `POST .../lease` |
| E-17 | `concurrent_writes_conflict` | two devices offline write `/doc.txt`; online → both `conflicts()` = 2 heads, same winner (higher seq); `Event::Conflict`; `resolve(loser)` → one head with 2 parents | — |
| E-18 | `versions_at_restore` | v1..v3; `versions()`; `at(v1)` bytes; `restore(v1)` uploads no chunks, usage unchanged | — |
| E-19 | `delete_space` | admin non-owner → `not_admin`; owner `delete()` → `202`; no longer listed; reads → `NotFound` | `DELETE /v1/spaces/{id}` |
| E-20 | `checkpoint_truncate_bootstrap` | `checkpoint_every_batches = 20`; 50 batches → checkpoints; advance 8 days + maintenance → `oldest_seq > 1`; new device bootstraps (C-9.7) and reads every file; stale offline device with pending tree ops returns → `seq_truncated` → loads checkpoint, ops applied | `GET .../checkpoints` |
| E-21 | `checkpoint_objection` | checkpointer uses `debug_checkpoint_with_state_hash`; writer appends `objection`; `NOTIFY checkpoint_objection`; checkpoints list shows it; advance 8 days + maintenance → log behind it kept | — |
| E-22 | `quota_and_writer_limits` | quota 8 MiB: 6 MiB ok; 4 MiB → `WriteBlocked(quota_exceeded)`; lower quota to 1 MiB → meta op and delete still commit, new put blocked; exhaust the 1 MiB/day small-op allowance with meta ops until one is blocked with `quota_exceeded`, then `delete()` of a file with versions still commits (tombstone + tree delete batch is free, server.md S-9.5.4, C-10.5); Bob writer limit 1 MiB → blocked; `cancel_pending` unblocks the queue | — |
| E-23 | `retention_fast_forward` | default policy: v1..v5 same day, v6 day 2, delete another file; advance 31 days + maintenance → head kept, day-0 thinned to one, deleted file's version → `VersionGone`, usage drops; advance 30 more days → `blob_count` drops; `versions: none` namespace → superseded version gone after next maintenance | — |
| E-24 | `three_accounts_roles_and_removal` | Alice shares with Bob (writer), Carol (reader); Carol write → `not_writer` (local check and forced send); remove Bob → new epoch and DK; Bob cannot decrypt new content and loses the space from `spaces()`; others still read Bob's old versions | — |
| E-25 | `device_revoke_rotation` | D1 revokes D2: chain remove + rotate; `account-key` + epoch in own spaces; in Bob's space (Alice member) Alice posts `account-key`, Bob's client rotates within 60 s; D2 → `NoAccount`, cannot open new epoch. Variant: the account also has an own-key device D3 (C-18.2 approved Own → recoverable `add-key`); D1 (primary) revokes D2 successfully, the primary `rotate-key` carries exactly one `RecoveryWrap` for D3's key (sorted by `key_id`) that opens with the new primary seed to D3's current seed, and D3's client verifies the chain and keeps working | — |
| E-26 | `wrong_region_redirect` | rule answers the first `GET .../log` with `421 wrong_region` and `api` = an alias URL of the same server → client stores override and continues | — |
| E-27 | `share_link_read_only` | `share_link` on a file (promotion + link member); `open_link` with no account reads it; raw `POST .../log` with link auth rejected; `remove_member(link)` → link client cannot read new content | — |
| E-28 | `long_poll_mode` | two devices with `use_realtime = false` sync via `wait` | — |
| E-29 | `stale_keyring_and_device_seq_recovery` | admin appends an invite while A1's batch is signed → `stale_keyring` → re-sign → commit; copy A1's data dir, write twice, restore the copy, write → `bad_device_seq` → adopt server value, commit, no tamper | — |

### C-20.4 Tamper tests (spec 2.3, 6.5, 7.3, 4.2 MUSTs)

Each: three devices (writer A, writer B, verifier C) unless noted; after the finding,
assert the `Tamper` event (exactly once, with the `TamperCheck` named), the space is
faulted, later genuine batches are not applied, and local reads of the last verified state
still work.

| Id | Test | Manipulation (in C's responses) | Expected `TamperCheck` |
| --- | --- | --- | --- |
| T-01 | `forged_op_bytes` | flip a byte in an op `ct` of record k, re-chain heads | `MerkleRoot` |
| T-01b | `forged_op_bytes_realtime` | same on a realtime `BATCHES` push | `MerkleRoot` |
| T-02 | `forged_signature` | flip a byte of `sig`, re-chain | `BatchSignature` |
| T-03 | `altered_head` | change `head` of record k, no re-chain | `HeadChain` |
| T-04 | `reordered_same_device` | swap A's records k, k+1, re-chain | `DeviceSeq` |
| T-05 | `forked_view` | A and B write concurrently (both `seen_seq` = s); swap them for C only, re-chain; A writes again (`seen_head` from the real chain) | `SeenHead`; then restart C with the rules off (real log) → `NotExtending` |
| T-06 | `cut_in_middle` | drop B's record k, re-chain | `DeviceSeq` (B's next) or `SeenHead` |
| T-07 | `rolled_back_log` | after C verified seq 10: summary `seq = 8`, log after 10 empty | `LogRollback` |
| T-08 | `keyring_entry_by_non_admin` | inject a `member` entry signed by writer B (`debug_device_secret_keys`) | `KeyringAuthority` |
| T-09 | `keyring_tamper` | four sub-cases: body byte flipped → `KeyringSignature`; entry dropped → `KeyringChain`; empty after pin → `KeyringRollback`; different entry at the pinned index → `KeyringFork` | as listed |
| T-10 | `removed_writer_after_removal` | W pre-signs a batch (`debug_sign_batch_without_sending`), admin removes W; inject W's batch after the removal's anchor, re-chain | `KeyringAnchor` |
| T-11 | `replay_from_other_space` | inject a genuine batch of space Y into X, re-chain | `WrongSpace` |
| T-12 | `removed_device_batch` | D2 pre-signs; D1 revokes D2 (account-key with L > removal index); inject | `DeviceNotValid` |
| T-13 | `account_chain_tamper` | chain response: sig byte → `ChainSignature`; empty after pin → `ChainRollback`; different entry at the pinned index → `ChainFork` | as listed |
| T-14 | `keyring_log_fork` | C is shown a forked log (T-05 swap); an admin entry anchored at the real head arrives | `KeyringFork` |
| T-15 | `faulty_writer_edges` | B uses `debug_put_with_edges`; C reads → `FaultyWriter` event and error; space not faulted (authentic writer, not server tamper) | — |
| T-16 | `non_canonical_encoding` | re-encode record k's batch with a non-minimal integer, re-chain | `NonCanonical` |
| T-17 | `chunk_tamper` | flip a byte in a `chunks/read` ciphertext → read error, cache not polluted; space not faulted | — |
| T-18 | `space_id_mismatch_on_create` | `POST /v1/spaces` response replaced with another id | `ServerResponse` |
| T-19 | `op_epoch_not_current` | after an epoch rotation, B signs a batch with the current `keyring_len` whose op carries the previous epoch (`debug_sign_batch_with_epoch`); inject, re-chain | `EpochAtKeyring` |

### C-20.5 Coverage of the 40 calls

Each scenario declares `const COVERS: &[Call]` and asserts at its end that each listed call
appears in its devices' call logs. A plain unit test in the crate checks that the union of
all `COVERS` equals the 40 calls below.

| Call | Scenarios |
| --- | --- |
| `GET /.well-known/fsync.json` | E-01 |
| `POST /v1/sessions` | E-01, E-02 |
| `POST /v1/sessions/{id}/prove` | E-01, E-02 |
| `DELETE /v1/sessions/current` | E-02 |
| `POST /v1/accounts` | E-01, E-07 |
| `GET /v1/me` | E-01, E-07 |
| `GET /v1/accounts/{id}/chain` | E-03, E-05, E-06 |
| `POST /v1/accounts/{id}/chain` | E-03, E-05, E-06, E-25 |
| `POST /v1/enrollments` | E-03, E-04 |
| `GET /v1/enrollments` | E-03 |
| `GET /v1/enrollments/{id}` | E-03, E-04 |
| `DELETE /v1/enrollments/{id}` | E-04 |
| `POST /v1/recovery/master-blob` | E-06 |
| `PUT /v1/me/master-blob` | E-06 |
| `POST /v1/me/reset` | E-07 |
| `DELETE /v1/me/reset` | E-07 |
| `GET /v1/namespaces/{ns}` | E-08, E-03 |
| `GET /v1/me/usage` | E-08, E-22 |
| `GET /v1/spaces/{id}/usage` | E-13, E-22 |
| `POST /v1/spaces` | E-09 |
| `GET /v1/spaces` | E-09 |
| `GET /v1/spaces/{id}` | E-09 |
| `GET /v1/spaces/{id}/keyring` | E-09 |
| `POST /v1/keyring` | E-12, E-16, E-20 |
| `GET /v1/spaces/{id}/log` | E-10, E-28 |
| `POST /v1/spaces/{id}/log` | E-10 |
| `POST /v1/spaces/{id}/lease` | E-16 |
| `GET /v1/spaces/{id}/checkpoints` | E-20, E-21 |
| `DELETE /v1/spaces/{id}` | E-19 |
| `POST /v1/spaces/{id}/invites/{id}/send` | E-12 |
| `GET /v1/invites/{id}` | E-12 |
| `POST /v1/invites/{id}/accept` | E-12 |
| `GET /v1/spaces/{id}/invites` | E-12 |
| `GET /v1/me/invites` | E-12 |
| `POST /v1/spaces/{id}/reservations` | E-10 |
| `POST /v1/spaces/{id}/chunks/have` | E-08 |
| `PUT /v1/spaces/{id}/chunks` | E-10 |
| `POST /v1/spaces/{id}/manifests/{id}/edges` | E-10 |
| `POST /v1/spaces/{id}/chunks/read` | E-10 |
| `GET /v1/realtime` | E-15 (and every realtime-mode test) |

Sub-manifest objects (manifests over 4 MiB, i.e. tens of GiB of content) are covered by
chunk crate unit tests, not E2E.

---

## C-21 Wasm smoke test

`crates/fsync-client/src/wasm_tests.rs`, `#[cfg(all(test, target_arch = "wasm32"))]`,
`wasm_bindgen_test` (node is the default runner target; no `run_in_browser`). No server, no
network: `MemoryStore`, a `Clock` returning a fixed time, and a `ScriptedTransport` with no
responses.

| Id | Test | Covers |
| --- | --- | --- |
| W-1 | `crypto_roundtrip` | device keygen, composite sign/verify, hybrid KEM wrap/unwrap, AEAD, master key text round trip, getrandom in node |
| W-2 | `chunk_object_roundtrip` | 3 MiB pseudo-random input (BLAKE3 XOF of a fixed seed) through `ObjectWriter`; manifest open; every chunk ID and segment tag verified; bytes equal; `edges_hash` recomputed equal |
| W-3 | `memory_store_semantics` | commit atomicity, scan ranges, DeleteRange, blobs |
| W-4 | `offline_space_build_and_verify` | entry 0 → proto `chain::AccountState`; genesis + epoch 0 built by `keyring::build` and verified by proto `keyring::KeyringState` with C-6.7 against the local chain; one batch (tree create, version op for W-2's object, meta op) built and signed by `log::build`; head computed; `log::verify` accepts it; ops applied; overlay lists the node with its name and meta; FK unwrapped and the object read back from `Pending` blobs. Negative: flipped op byte → `MerkleRoot`; wrong head → `HeadChain`; `keyring_len` beyond the keyring → `KeyringIncomplete` |
| W-5 | `client_vectors` | `testvectors/client.json` (C-21.1) reproduced on wasm |

### C-21.1 Client test vectors

`testvectors/client.json`, generated by the native test `client_vectors_generate` (writes
the file only when `FSYNC_REGEN_VECTORS=1`, otherwise compares) and checked natively and
in W-5:

```json
{
  "pairing_code": [{ "device_id": "<hex16>", "dkem_public": "<hex>", "dsig_public": "<hex>", "fp": "<hex32>", "display": "XXXX-XXXX" }],
  "local_record": [{ "payload": "<hex>", "check": "<hex16>" }]
}
```

Inputs are fixed byte patterns (`0x00 0x01 0x02 …`) so the file can be regenerated anywhere.

---

## C-22 Spec issues

Each: the problem, the resolution used here, why. Items marked (→ X) need agreement from
area X.

- **SI-1 Session lifetime.** API Sessions and spec 14.2 say 1 hour; spec 15.1 says
  "Session token lifetime 24 hours". Resolution: the client never assumes a lifetime; it uses
  `expires_at` (C-7.3). (→ server.md picks one; suggest 1 h per 14.2.)
- **SI-2 Realtime PROVE.** Spec 12.1: `PROVE {sig}` plus a TLS exporter where available;
  API Realtime: `Prove = {mac}` over nonces only. Resolution: API form, no exporter
  (browsers cannot expose it; the MAC under the KEM-agreed session key already binds the
  connection to the device).
- **SI-3 `space_id` in the genesis entry is circular.** `KeyringEntry.space_id` is signed and
  hashed, but `space_id = BLAKE3(ctx || genesis entry)[0..16]`. Resolution: the genesis
  entry's `space_id` field is `0^16` and `space_id` is computed over that encoding, as
  `account_id` is in chain entry 0 (API Accounts). Also the genesis body needs the owner's
  account key ID (spec 4.2 "every membership names the account key"); encoding.md E-6.3
  carries it in the owner's `MemberRecord` in `GenesisBody.members`. (encoding.md E-4,
  E-17 #1)
- **SI-4 Keyring length vs index.** `Batch.keyring_len` is a length (6.4 step 2 compares
  with "current length"), `SpaceSummary.keyring_n` and `Subscribe.keyring_n` are indices,
  6.5 step 3 says "at keyring entry `keyring_len`". Resolution: `keyring_len` = number of
  entries; role checks use the state after entries `0..keyring_len-1`; `Subscribe` sends
  the last verified index (the client always holds the genesis before subscribing).
  (→ server.md, encoding.md)
- **SI-5 Step 6.5.4 is off by one and needs exact anchoring.** "keyring_len is at least the
  index of every keyring entry anchored before this batch" would let a batch omit the entry
  itself (`keyring_len = n` excludes entry `n`). And without a server rule that a keyring
  entry's `log_seq` equals the log's current seq at commit, an honest history fails the check
  (an admin who saw seq 100 appends after batch 101 committed). Resolution: the server MUST
  reject a keyring entry whose `(log_seq, log_head)` is not the current head
  (`head_conflict`); the client checks C-9.2 step 4 (a) and (b), which together mean
  "`keyring_len` equals the number of entries anchored before the batch". Withholding a
  keyring entry while showing later batches is detected once any other member's batch
  references it (same limit as 6.5). (→ server.md)
- **SI-6 Empty log.** First `seq`, `head_0`, first `device_seq`, `seen_seq` before any batch
  are not defined. Resolution: C-9.1 (1, `0^32`, 1, 0). (→ encoding.md, server.md)
- **SI-7 Checks after bootstrapping from a checkpoint.** Steps 5 and 6 need history the
  client does not have after truncation. Resolution: step 5 accepts the first batch of a
  device not seen since the checkpoint; step 6 is skipped for `seen_seq` before the
  checkpoint (C-9.2). Both are bounded by the checkpoint signer's trust.
- **SI-8 Reading the manifest chunk.** `chunks/read` requires "an edge to each chunk", but a
  manifest's own chunk is not in its edge list. Resolution: the server MUST also serve
  `chunk_id == manifest_id` for a manifest the space references. (→ server.md)
- **SI-9 Checkpoint manifests.** The checkpoint `manifest_id` is referenced by a keyring
  entry, not by an op, so 10.3 step 2 ("a retained op referencing the manifest") and 10.4
  step 3 (live on op commit) do not cover it; and nothing says how members get the key of
  that manifest (a key from STK would let removed members read future checkpoints, since STK
  never rotates). Resolution: adopt prolly-tree.md PT-8.1/8.2 (`CheckpointRoot` under
  `K_ckpt` from `SEK_e` of the entry's epoch) and PT-4.3 (pages are manifests; a manifest
  that is an edge target of a live manifest is readable in the space; the checkpoint
  entry makes its `CheckpointRoot` live). (→ server.md)
- **SI-10 Master blob and primary-key rotation.** Spec 4.6 derives "a wrapping key that
  encrypts the primary account key's private half", and `PUT /v1/me/master-blob` must be
  called when the primary key rotates, which 4.2 requires on every device removal. With a
  symmetric wrapping key the rotating device needs the master key, which devices do not
  keep. Resolution (agreed in the consistency review): the master key also derives a KEM
  pair, `KemKeyPair::from_seed(KDF(M, "fsync master kem seed v1", ""))`; its public
  half is `master_kem_public` (`bstr / null`, null only for machine accounts) in
  `CreateBody` and `MasterKeyBody`; the blob is `0x01 || 0x01 || account_id || key_id ||
  u32_be(generation) || kem_wrap(master_kem_public, primary_seed,
  AccountKeyToMaster{account_id, key_id, generation})`, so any primary holder re-wraps after
  rotating the primary key (C-14.4 step 3). There is no fallback that re-keys the master
  on revocation; replacing the master key stays the person's choice (spec 4.6).
  (crypto.md C-18.3/C-18.4, encoding.md E-5.2)
- **SI-11 `rotate-key` of a recoverable key** has no `wrapped_to_primary`, so after rotation
  the master key can no longer recover it. Resolution: `rotate-key` carries a new
  `wrapped_to_primary` when the key is recoverable. (→ encoding.md)
- **SI-12 Mount key never rotates.** Parent members hold the parent's mount private key; a
  child's new epochs are wrapped to the parent's mount public key; a removed parent member
  therefore reads the child's new epochs. Resolution: any epoch that removes a member or link
  also generates a new mount key pair (new public in the epoch body); descendants' epochs in
  the same request wrap to the new public. (encoding.md: `epoch` body gains
  `mount_public` when rotated; a child's `ParentWrap {wrapped, mount_public, mount_key_id}`
  carries the parent mount key itself, so a member of the child who cannot read the parent
  can still rotate the child (C-8.5 target rule), and the client finds the matching parent
  epoch as in C-8.4 step 4). A grant without history also rotates the mount key and
  re-keys every descendant with a history break (C-14.1; spec 4.4).
- **SI-13 New devices cannot find their account.** `POST /v1/accounts` for a bound identity
  returns `invalid_request` without the account; `EnrollmentCreateResponse`, `Enrollment`
  and `MasterBlob` lack `account_id`; `GET .../chain` needs a session, yet self-enrollment and
  recovery must read the chain to build `n` and `prev` before having a session.
  Resolution (additive, allowed by API Conventions): `account_id` in those three responses
  and as a Problem extension member on that `invalid_request`; `GET .../chain` accepts the
  `FSync-Id-Token` header for the identity's own account. (→ server.md)
- **SI-14 Enrollment code authenticates nothing.** The server picks `code`, so a malicious
  server could show the approving device its own keys under the real code. Resolution: both
  devices also show a fingerprint of the requesting device's keys (C-6.5).
- **SI-15 Invite secret verification by other admins.** 7.4 says the invite entry commits to
  the secret and "the admin device" checks the MAC; 7.3 lists an "optional verification
  key". A plain commitment lets only the inviter's device (which knows `I`) check; a
  plaintext key would let the server forge; a key every member can read (an earlier
  encoding.md draft sealed `I` under a key from `SEK_e`) lets a reader colluding with the
  server forge an acceptance and get a substituted account added (crypto.md S-10).
  Resolution (agreed in the consistency review): `InviteCreate.secret` is `[+ MemberWrap] /
  null`, KEM wraps of `K_inv` to the account key of every person admin and the owner,
  direct or inherited, when the invite entry is signed (`InviteMacKeyToAdmin`); an admin
  device completes a secret-bearing invite only if it can unwrap `K_inv` and the MAC over
  `Acceptance::mac_input()` verifies (C-13.2, C-13.4). Admins added later cannot complete
  that invite; they leave it or cancel and re-invite. (crypto.md C-20, encoding.md E-6.3,
  E-11)
- **SI-16 Write links.** 7.6 derives a signing pair "for write links", but API Sessions says
  link clients may call only read calls, and a link has no account chain to verify its
  signatures. The SDK issues read-only links.
- **SI-17 `recovery.export()`** (13.3) "wraps the account root key"; 4.6 has no export, only
  issuing a new master key. Resolution: `replace_master_key()`.
- **SI-18 `devices.revoke` "triggers epoch rotation in every space it belonged to"** (13.3).
  Devices are not space members, and only admins append epochs. Resolution: C-14.4 —
  `account-key` entries where the account is a member, epoch rotations where it is admin,
  and admins rotate on seeing `account-key` entries.
- **SI-19 Reservation size.** "Reject any upload whose length exceeds its reservation": body
  length or chunk bytes? Resolution: the sum of `ciphertext` lengths (what quota counts).
  (→ server.md)
- **SI-20 Reservation reuse.** Whether one reservation spans several `PUT` requests is not
  specified. The client uses each reservation for one completed `PUT`. After an
  interruption or a temporary error, it tries the same reservation first and reserves
  again if the server has released it.
- **SI-21 Promotion commit.** 7.5 commits "genesis, epoch and checkpoint entries" of `S'`
  with the parent's batch in one transaction, but `POST /v1/spaces` takes only
  `[genesis, epoch0]` and `POST /v1/keyring` appends to existing spaces. Resolution:
  `POST /v1/keyring` may create a space when its entries for a new `space_id` start with a
  genesis naming an existing parent the caller administers (C-14.2), followed by its epoch 0
  and the seq-0 checkpoint (PT-8.7); inherited members are in `GenesisBody.members` only.
  The same request carries the child's `version` batches (signed with `keyring_len` = the
  child's entry count, `seen = (0, HEAD_0)`) and the parent's `mount`/`moved`/`delete`
  batches, so the child references every content manifest it inherits from the first
  committed state: a seq-0 checkpoint whose tree held re-issued heads would give the server
  no reference from the child to the content, and the content would be lost to the child
  once the parent's superseded versions age out. Pages and the `CheckpointRoot` are
  uploaded and their edges registered through the parent's paths before the commit.
  (server.md S-9.3)
- **SI-22 Edge lists with sub-manifests.** 5.3 "every data chunk and sub-manifest" does not
  say whether a root's edge list is flattened. The client registers exactly the list the
  chunk crate produces and reads every chunk under the root `manifest_id`, which requires the
  flattened form. (→ chunker.md)
- **SI-23 "not removed before the account's minimum chain length".** Read as: a device
  removed at chain index `r` is still valid for a keyring prefix whose minimum chain length
  for that account is `L <= r` (C-6.7). This is deterministic for all clients; the removal
  takes effect in a space with the `account-key` entry.
- **SI-24 Keyring `log_head` is never checked by clients** in the spec. Resolution: clients
  compare it with their own head at `log_seq` (C-8.2), which detects a server that shows
  the keyring of one fork with the log of another.
- **SI-25 Server-side idempotency of batches** must be checked before the commit rules, or a
  resent batch whose first attempt committed gets `bad_device_seq`. Resolution: server
  returns the original `ACK` for a byte-identical batch; the client also handles the other
  order (C-17.4). (→ server.md)
- **SI-26 KeyringAppend ordering.** Not said whether batches in a `KeyringAppend` commit
  before or after its entries. Resolution: all entries first, then batches in array order
  (batches are signed with `keyring_len` including the entries). (→ server.md)
- **SI-27 Keyring and log `after` default.** The log call states no default for `after`; the
  keyring and chain calls default to "from the start" but no value of `after` expresses it.
  Resolution: the client omits `after` for a full read and otherwise passes the last index
  it wants excluded; for logs it always passes `after` (0 = from the first batch).
- **SI-28 `HaveRequest` "at most 5,000"** is fixed while `edge_slice` is instance-specific.
  Resolution: `min(5000, edge_slice)`.
- **SI-29 Machine-account expiry** is time-based and enforced by the server; clients cannot
  reach a deterministic decision from the log. Resolution: clients do not reject a machine
  member's batches by time; they rely on the server and on admins removing expired members.
- **SI-30 "An op that fails to decrypt has no effect" vs missing keys.** Spec 7.1/6.8 make
  undecryptable ops deterministic no-ops, but a member granted access without history
  (spec 4.4) lacks the SEK of earlier epochs: treating those ops as no-ops would build a
  different tree from everyone else's, and that member would then object to honest
  checkpoints. Resolution: an AEAD failure with the key held is a deterministic no-effect
  (`FaultyOp`); an op under an epoch the member cannot obtain is never applied, and such a
  member starts from the newest checkpoint it can open even when the log is retained, and
  never verifies or objects to checkpoints covering ops it cannot decrypt (C-9.3 step 0,
  C-9.7 case 3, C-12.4). (prolly-tree.md PT-7.1)
- **SI-31 Client-detected rule violations need server enforcement.** Several encoding.md L1
  and L2 rules are checked by every client as tamper; if the server did not enforce them, a
  buggy or malicious writer or admin could commit data that makes every client fault the
  space. Resolution: the server runs the same proto validators before commit (C-23.5 item
  13), and the client treats any L1 failure in a served batch or entry as tamper
  (`NonCanonical`/`KeyringRule`), not as `FaultyOp`. (server.md S-9.2/S-9.3.1, encoding.md
  E-2.8)
- **SI-32 "`ParentWrap.mount_public` equals the parent's mount key current at the entry's
  anchor" is not deterministic.** The consistency review asks parent-and-child members to
  check, as client L2, that `ParentWrap.mount_public` equals the parent's mount public key
  "current at the entry's anchor". The anchor `(log_seq, log_head)` is a position in the
  child's log, which says nothing about how far the parent's separate keyring had advanced,
  so two clients could resolve "current" differently and one would fault the space while
  the other accepts it. Resolution (closest deterministic form, C-8.2): the key MUST be a
  genuine mount key of the parent (genesis or some `EpochBody.mount_public` in the parent's
  verified keyring, refetched once if absent) and MUST NOT be older than the key named by
  the child's previous `ParentWrap`; a `HistoryBridge.parent_wrap` MUST name the same key as
  epoch `e-1`'s `EpochBody.parent_wrap`. Freshness beyond that is guaranteed by the server
  rule that every parent mount rotation re-keys all descendants in the same request (spec
  7.4 step 5, C-14.5). Adopted by the consistency review: encoding.md E-6.4 and E-18.5 state
  the check in this form and delete the "current at the entry's anchor" wording; the check
  is client L2 only, for members of both spaces, and the server checks L1 only.
- **SI-33 Descendant break epochs must rotate the descendant's own mount key.** The review's
  resolution for grants without history (C-14.1) gives each descendant `D` a history-break
  epoch with "new SEK, DK carried forward, `parent_wrap` to the parent's new mount key, and a
  HistoryBridge", and requires a new mount pair only in the epoch that follows the
  (non-inherited) `MemberAdd` without history. If `D`'s mount key were carried forward, the
  new member would read `D`'s new SEK through the parent's mount key, unwrap `D`'s old mount
  seed from it, and read the full history of `D`'s own descendants (the same leak one level
  down). Resolution: the client also gives every such `D` epoch a new mount pair (non-null
  `mount_public`), and `D`'s descendants get their own break epochs in the same request.
  This is now a single-space rule adopted by the consistency review and enforced by
  `KeyringState::apply` on server and client (encoding.md E-6.4/E-2.9 item 5, server.md
  K4): every `epoch` entry whose `history` is a `HistoryBridge`, and every `epoch` entry
  that ends a removal run, has a non-null `mount_public` (C-8.2). Verifiers still cannot
  tell from `D`'s keyring alone whether an inherited `MemberAdd` was granted with or
  without history (the invite lives in the ancestor), so the client does not reject an
  inherited add that is not followed by a break epoch; the server checks presence and
  adjacency of the descendant break epoch across the request (server.md S-9.3.2).
- **SI-34 Local view support (§9.2, resolved).** Each device registers the
  definition shipped by its app. Local query and subscription build from
  the folded tree. Published ranges check a sample or, on request, the full
  rebuilt root. A stale or failed publication falls back to local rows.
  The announcement alone does not change the state hash. The companion
  metadata field commits the publication descriptor to the tree.
- **SI-35 Links are not inherited (spec 7.5 "the parent's members copied as inherited").**
  Spec 7.5 does not exclude links, but the server keys `link_token` by `token_hash` alone
  and maps a bearer to one space (server.md S-4.4, S-7.4; API Sessions "its one space"), so
  an inherited link record or a copied genesis link would remap the bearer and the link
  would lose the space it was created for. Resolution (consistency review): propagation and
  promotion genesis copy only person and machine members (C-14.1, C-14.2); removing a link
  still rotates the mount key and re-keys descendants (C-14.3); a link client does not
  follow mounts (C-14.6). Note: a link holder can still derive the parent mount seed
  from the parent's `mount_wrap`, so it could decrypt a child's keys if the server served
  them; it is the server's `not_member` answer, not cryptography, that keeps the link out
  of children. The SDK issues only read-only links.
- **SI-36 "Exactly the parent's current members" in a promoted genesis is not observable to
  a later verifier.** The consistency review asks clients to check, as L2, that
  `GenesisBody.members` equals the parent's current person and machine members. The server
  can check this exactly at commit; a client that verifies `S'` later cannot know which
  prefix of the parent's keyring was current when the genesis committed (the same problem
  as SI-32). Resolution (closest deterministic form, C-8.2): the member set MUST equal the
  parent's person and machine membership at the `keyring_len` of the parent batch carrying
  the `mount` op for `S'` when this client has verified it, and otherwise at some prefix
  of the parent's verified keyring (refetched once). Every honest promotion passes both
  forms, and a genesis that omits or alters members matches no prefix. (→ encoding.md
  E-6.4 should state the client form this way; server.md S-9.3.1 keeps the exact
  "current" check.)
- **SI-37 A `tree`-only delete is not free while over quota.** The consistency review makes a
  batch free when every op is a `tombstone`/`objection` or a 256-byte `tree` op whose
  `node_tag` matches a `tombstone` in the same batch (server.md S-9.5.4). Deleting a node
  without versions (folder, empty document) has no tombstone (`TombstonePlain.parents` is
  `[+ h32]`), so it is charged to the small-op allowance and can be refused with
  `quota_exceeded` once the allowance is spent. Spec 11.4 requires only tombstones to be
  accepted, so this is compliant; the client reports it as `WriteBlocked(quota_exceeded)`
  like any other blocked write (C-16.4).

---

## C-23 Dependencies on other areas

### C-23.1 crypto.md / `fsync-crypto`

The owner's signatures (crypto.md C-26) are normative; the client uses exactly these:

- `rng::{fill, random32, u32}` (`u32` for C-17.2 backoff jitter). All over getrandom 0.4
  (`wasm_js` on wasm32).
- `hash::{hash, mac, kdf, ct_eq}`; `ctx` consts including those of C-0.2.
- `secret::*` newtypes (`KeySeed`, `SpaceEpochKey`, `SpaceTagKey`, `DedupKey`, `FileKey`,
  `ChunkKey`, `BridgeKey`, `MasterKey`, `LinkSecret`, `InviteSecret`, `SessionKey`, ...):
  the only secret key types in the client.
- `kem::{KemKeyPair, KemPublicKey, KemCiphertext}`, `sig::{SigKeyPair, SigPublicKey,
  Signature}` (generate, `from_seed`, `seed`, `public_key`, `decapsulate`,
  `sign(ctx, parts)`/`verify(ctx, parts, sig)`, which prepend `ctx` themselves; the client
  always passes proto's `X::SIG_CTX` and `[x.signed_body()]`, never `signing_input()`).
- `device::DeviceKeys {kem, sig}` with `generate() -> ([u8; 16], DeviceKeys)`,
  `from_seeds`, `device_id()`: the single device key type (C-6.1); the client wraps the ID in
  proto `DeviceId`.
- `wrap::{kem_wrap, kem_unwrap, sym_wrap, sym_unwrap}` with the typed `KemWrapAd` /
  `SymWrapAd` (C-12.2/C-12.3, the only definition of wrap AD). Variants the client uses,
  with the fields the consistency review fixed (all big-endian inside crypto):
  `EpochKeyToMember`/`BridgeKeyToMember {space_id, epoch, member, key_id, key_gen}`;
  `EpochKeyToLink`/`BridgeKeyToLink {space_id, epoch, link_id}`;
  `EpochKeyToParentMount`/`BridgeKeyToParentMount {space_id, epoch, parent_space_id,
  mount_key_id}` (0x06 is used for `HistoryBridge.parent_wrap`, C-8.4 step 3, C-14.1);
  `AccountKeyToDevice {account_id, key_id, generation, device_id}`;
  `AccountKeyToPrimary {account_id, key_id, generation, primary_generation}`;
  `AccountKeyToMaster {account_id, key_id, generation}`;
  `InviteMacKeyToAdmin {space_id, invite_id, member, key_id, key_gen}`; `SymWrapAd::{FileKey
  {space_id, epoch, version_id}, MetaStk, MetaDk, MetaMountSeed, History, Bridge}`. Every
  symmetric wrap is the 73-byte `SymWrap`.
- `aead::{seal, open, random_nonce}`.
- `space`: `SpaceEpochKey::{op_key, file_key_wrap_key, meta_key, history_key, live_root}`,
  `SpaceTagKey::{node_tag, tree_state_key, tree_boundary_key}`, `DedupKey` methods (used by
  the chunk crate, not directly by the client), `BridgeKey::as_aead_key`. `K_ckpt` is
  prolly-tree.md's (PT-8.2).
- `session::{sign_session, session_key(ss, account_id, device_id, client_nonce,
  server_nonce), body_hash}`, `SessionKey::{request_mac, connect_mac}`.
- `master`: `MasterKey::{generate, parse, to_display_string, signing_key_pair,
  kem_key_pair}` (the master KEM pair from `KDF(M, "fsync master kem seed v1", "")`,
  crypto.md C-18.3), `seal_blob`/`open_blob` in the KEM form
  of crypto.md C-18.4 (C-22 SI-10). Group display for the ceremony (`group(i)`, QR bytes)
  is computed by the client from `to_display_string()` and the 37-byte payload if crypto
  does not expose them.
- `link`: `LinkSecret::{generate, kem_key_pair, bearer}`, `link::bearer_hash`.
- `invite`: `InviteSecret::{generate, mac_key}`, `acceptance_mac(&K_inv, &mac_input)` and
  `verify_acceptance_mac` over proto's `Acceptance::mac_input()` bytes (C-13.2).
- `ids::safety_number(a, b)` (C-6.6).

### C-23.2 encoding.md / `fsync-proto`

- Deterministic CBOR `codec::{Encoder, Decoder, from_slice, from_seq, Encode, Decode}` (no
  floats, E-2.2), with `MapDecoder::{req, opt, req_int, opt_int}` and
  `Decoder::map_entries()` (E-16.1) for every map the client decodes (C-5.2).
- `ids`: the newtypes of C-0.1 (the only source of `ChunkId`, `ManifestId`, `NodeId`,
  `SpaceId`, ...), `HEAD_0`, `TOMBSTONE_MARKER`, `MOVED_MARKER`, and `account_id`,
  `device_id(dsig, dkem)`, `key_id(generation-0 public)`, `space_id`, `mount_key_id`,
  `link_id`, `version_id(node_tag, content, sorted_parents)`, `edges_hash`.
- `ErrorCode` (including `Internal`, `Unavailable`, C-17.4), `Problem` (with extension
  members `account_id: Option<AccountId>`, `space_id: Option<SpaceId>`, `api`, `seq`,
  `keyring_n`, `oldest_seq`, `retry_after`, `region`).
- JSON request/response types of all 40 calls; `LogRecord`, `ChunkUpload`, `ChunkRead`,
  `SpaceCreate`, `KeyringAppend`, `Acceptance` (`SIG_CTX`, `signed_body()`, `mac_input()`,
  `sign(&SigKeyPair)`, `verify(&SigPublicKey)`), realtime `Message` and bodies.
- The additive members of encoding.md E-16.3 `api` (and E-15) that server and client share
  through these serde types, by these exact names: `EnrollmentCreateResponse.account_id:
  Hex32`, `Enrollment.account_id: Hex32`, `MasterBlob.account_id: Hex32` (always serialized
  by the server; `Option` with `#[serde(default)]` when decoding: the client treats a
  missing value as `Error::Protocol` where it needs one, C-18.2 to C-18.4);
  `ReadRequest.via: Option<Vec<Hex32>>` (≤ 64, omitted when absent), `Me.kind: "person" | "machine"` and `Me.owner: Option<Hex32>`;
  `AccountCreateRequest` as an untagged enum of the person form `{id_token, entry,
  master_blob}` (C-18.1) and the machine form `{kind:
  "machine", entry}` sent by the owner after registration in its chain.
  Problems can include `account_id` and `space_id`.
- Keyring L2 rules the client inherits through `KeyringState::apply` (encoding.md E-6.4,
  E-2.9, E-21.2; C-8.2): classification of a direct `MemberAdd` by `wraps` alone
  (history-less iff `wraps = []`, with `first_epoch` = next epoch and an immediately
  following `HistoryBridge` epoch; a with-history add carries the `sek` wrap of the epoch
  current at `n-1`; with an invite, `wraps = []` iff `with_history = false`), with
  `pending_epoch()` true after a history-less add as after a removal run; and the
  single-space `mount_public` rule (non-null in every `HistoryBridge` epoch and every epoch
  that ends a removal run).
- Account-key reference rule (encoding.md E-6.2/E-6.4): `(key_id, key_gen)` present in the
  subject's chain at prefix `chain_len`, `chain_len` ≤ the subject's chain length,
  `AccountKeyBody.public` equal to the chain's key; every KEM wrap to a member takes the
  public key from the verified chain via `AccountState::generation_at`. `apply` has no
  chain access, so the client checks this outside `apply` (C-8.2).
- Links never inherited (encoding.md E-6.4 cross-space rule restricted to persons and
  machines). The client rejects a genesis link record with `inherited = true` (C-8.2);
  encoding.md could make "`kind = link` ⇒ `inherited = false`" an L1 `MemberRecord` rule so
  that `apply` covers inherited `MemberAdd`s too (suggestion, not assumed here).
- Genesis-copies-parent rule (encoding.md E-6.4): the client form is C-8.2 / C-22 SI-36.
- Signing everywhere: `sig.sign(X::SIG_CTX, &[&x.signed_body()])` /
  `pk.verify(X::SIG_CTX, &[&x.signed_body()], &sig)`, or the proto helpers that do exactly
  this (`X::sign(&SigKeyPair)`, `Acceptance::verify`, `verify_batch_static`,
  `AccountState::apply`, `KeyringState::apply`). `signing_input()` is `#[cfg(test)]`/vector
  only and is never passed to crypto (E-3.2).
- `chain::ChainEntry` + every body (with `master_kem_public` in `CreateBody` and
  `MasterKeyBody`); `SIG_CTX`, `signed_body()`, `sign(&SigKeyPair)`, `hash()`.
- `keyring::KeyringEntry` + every body, including: `GenesisBody.members`;
  `InviteCreate.secret: [+ MemberWrap] / null` (writer rule only) and `InviteCancel`;
  `EpochBody {stk_wrap, dk_wrap, mount_wrap, epoch, wraps: [* MemberWrap], history,
  parent_wrap, mount_public}` with 73-byte `SymWrap`s (`wraps` may be empty: exactness
  alone governs it, e.g. promotion epoch 0 after an all-inherited genesis, C-14.2, with an
  E-19 vector); `ParentWrap {wrapped, mount_public,
  mount_key_id}` (L1 `mount_key_id = ids::mount_key_id(mount_public)`, suite equality);
  `HistoryBridge {box, wraps, parent_wrap: ParentWrap / null}` (non-null iff the genesis
  parent is non-null; bridge key under `BridgeKeyToParentMount`); `MemberRecord.chain_len`;
  L1 `first_epoch = 0` for inherited records; `CheckpointBody {seq, head, edges_hash,
  state_hash, manifest_id}`; `SIG_CTX`, `signed_body()`, `sign(&SigKeyPair)`, `hash()`.
- `log::{Batch, next_head, merkle_root}`, `Batch::{SIG_CTX, signed_body, sign, id,
  compute_root}` (`batch_id` with `fsync batch id v1`, E-10.3); `op::{OpEnvelope,
  PayloadHeader, PayloadBody, pad_payload, unpad_payload, seal_op, open_op}` with
  `seal_op(k_op, space_id, envelope_fields, header, body) -> OpEnvelope` and
  `open_op(k_op, space_id, env) -> (PayloadHeader, PayloadBody)` (C-9.3, C-9.5) and
  `FkWrap = bstr .size 73`;
  `MovedPlain.parents: [* h32]`, `TombstonePlain.parents: [+ h32]`.
- **Verification state machines (encoding.md E-21)**, shared with the server and the only
  implementation of who-may-sign and the L2 rules:
  - `chain::AccountState`: incremental, cloneable, snapshot-encodable; `apply(entry_bytes)`
    → `Applied`; exposes the C-6.3 state at any chain length.
  - `keyring::KeyringState`: incremental, cloneable, snapshot-encodable;
    `apply(entry_bytes, device_validity_callback)` → `Applied` summary; queries at any
    prefix length `k` (role, checkpointer, member key, `min_chain_len` per C-6.7, epoch,
    mount key and `mount_key_id`, invites, policy, checkpoints). Enforces every L1 rule,
    the suite equality rule (E-2.8) and the server-checkable E-6.4 L2 rules (C-8.2).
  - `log::verify_batch_static(bytes, space, min_suite, key_fn)` (E-21.3, the owner's
    signature): canonical decoding, every batch/op L1 rule (including `version_id`, `ct`
    length, suite equality), Merkle root, signature with the key `key_fn(account, device,
    keyring_len)` returns. The client owns the order of the remaining C-9.2 steps.
  - `plain::server_view` is the server's; the client does not use it.
- `MemberRecord.chain_len` and the C-6.7 `L(A, k)` definition: encoding.md E-6.2 should state
  that genesis member records count as add records (C-6.7).

### C-23.3 chunker.md / `fsync-chunk`

The owner's signatures (chunker.md C-16) are normative:

- `SpaceChunking::new(&DedupKey) -> Arc<SpaceChunking>`, cached per DK in `KeyCache`
  (C-8.4) and shared with the tree crate.
- `ObjectWriter::new(Arc<SpaceChunking>, FileKey)`, `write(&[u8]) -> WriteProgress
  {consumed, sealed}`, `finish(media_type) -> FinishedObject {sealed, manifest_id,
  manifest, edges, edges_hash, size}` (streaming, bounded memory; C-10.1).
- `Manifest::open_root(&FileKey, &ManifestId, container)`, `SubManifest::open(&SubRef,
  container)`, `edge_list(&Manifest, &[SubManifest])`, `edges_hash(&[ChunkId])`,
  `plan_range(&[ChunkRef], range) -> Vec<ReadSpan>` (C-10.4).
- `seal_data_chunk(&SpaceChunking, data) -> (ChunkRef, SealedChunk)`,
  `open_data_chunk(&ChunkRef, container)`, `open_data_segments(&ChunkRef, first, last,
  bytes)`, `chunk_id(container)`. `ChunkRef.key` is crypto's `ChunkKey` (chunker.md drops
  its own `Key32`).
- Edge list order and flattening (C-22 SI-22).

### C-23.4 prolly-tree.md / `fsync-prolly`, `fsync-tree`

Used as specified in prolly-tree.md PT-9 (the owner's signatures are normative): PT-4.1
`PageStore`/`PageSink` with `via`, PT-5.3 `NodeRecord`/`Head` (`Head.fk` is a 73-byte
`SymWrap`), PT-5.4 `ROOT = 0^16`, PT-6.3 `Input`, PT-8 checkpoints. In particular the client
relies on:

- `TreeState::{initial, from_checkpoint, from_parts, apply, record, children, resolve, path,
  state_hash, checkpoint, unsafe_documents, overlay, last_applied, take_dirty}`;
  `TreeState::take_dirty() -> Vec<(Vec<u8>, Option<Vec<u8>>)>` (keys changed since the
  last call, for incremental persistence of the overlay, C-11.2) is added to PT-9.2 by the
  consistency review.
- Pages sealed with `fsync_chunk::seal_data_chunk` and opened only with
  `open_data_chunk_unsized` (chunker.md C-16.3/C-16.4), with `PageRef = [chunk_id, ck,
  nonce]` built from the returned `ChunkRef` and the same form as `CheckpointRoot.root`
  (C-11.1); `TreeState::checkpoint(&mut ChunkingCache, &DedupKey)` (PT-9.2, the owner's
  signature) with the newest DK; prolly `seal(u, &SpaceChunking, ..)` and `Builder` with
  `ChunkingCache::get(&dk)`.
- `checkpoint::{seal, open, edges, verify_incremental}`; `Builder` (promotion, PT-8.7: a
  tree with structure, names and metadata and no heads, C-14.2); `tree_keys(&SpaceTagKey)`;
  `payload::{encode_tree, encode_meta}` for building `tree`/`meta` payloads;
  `NodeRecord::{winner, in_conflict}`.
- `ChunkId`, `NodeId`, `SpaceId` are re-exports of `fsync_proto::ids`; `ChunkKey` and
  `DedupKey` are `fsync_crypto::secret` types.
- A cheap way to derive a provisional `TreeState` over the same `Reader` with a copied
  overlay (C-11.2).
- PT-7.1 rule 1 (`Undecryptable`) applies only when the key is held; ops under an epoch the
  member cannot obtain never reach the reducer (C-9.3 step 0), and such a member starts
  from a checkpoint it can open (C-9.7 case 3, PT-8.8).
- PT-7.1 rule 4 follows encoding.md E-9.2 (normative): a payload takes effect iff
  `engine_version <= V` and is interpreted with its own version; there is no `< V`
  rejection. The client's `Input` builder applies exactly the E-9.3 check (C-9.3 step 1a).
  `engine_version` is `u32` everywhere (`ENGINE_VERSION`, `DocState.engine_version`,
  `DocInput.engine_version`, PT-9.2).
- Every `doc` op that passes the L3 checks is passed as `Input::Doc{node: doc_id, engine,
  engine_version, payload}` to the verified fold (PT-6.3, PT-7.8). It calls
  `apply_document` with the verified digest for supported updates. `view`,
  `objection` and space-wide `snapshot` map to `Input::NoTreeEffect`. A
  document `snapshot` maps to `Input::Snapshot` (C-9.3).
- Promotion (PT-8.7, PT-13 S7): the seq-0 tree holds X as ROOT plus X's **live**
  descendants only, and `S'` has exactly the entries `[genesis, epoch 0, checkpoint]`
  (inherited members only in `GenesisBody.members`; `S'` batches use `keyring_len = 3`),
  as C-14.2 does.
- Metadata values are opaque bytes to the tree; `MetaValue` and its encoding are the
  client's (C-3.5).
- Children listing is ordered by name bytes then `node_id`; the client's duplicate-name rule
  (lowest `node_id`) uses `TreeState::children`/`resolve` accordingly (C-11.3).

### C-23.5 server.md / `fsync-server`

1. Keyring entries are accepted only when `(log_seq, log_head)` is the space's current head
   (`head_conflict` otherwise) (SI-5); this holds for every kind including `checkpoint` and
   `account-key`.
2. In `POST /v1/keyring`, all entries apply before any batch, batches in array order
   (SI-26); `expect` and `lease_id` as in the API.
3. A byte-identical resend of a committed batch returns the original `ACK` before the commit
   rules run (SI-25).
4. Additive `account_id` in `EnrollmentCreateResponse`, `Enrollment`, `MasterBlob`, and the
   `invalid_request` problem of `POST /v1/accounts` for a bound identity (SI-13).
5. `GET /v1/accounts/{id}/chain` accepts `FSync-Id-Token` for the identity's own account
   (SI-13).
6. `POST /v1/keyring` can create a child space from a genesis entry naming its parent,
   together with that space's epoch 0 and seq-0 checkpoint entries, the child's `version`
   batches (signed with `keyring_len` = the child's entry count, `seen = (0, HEAD_0)`) and
   several parent batches, atomically (SI-21, C-14.2). Server.md S-9.3 applies all entries
   (step 6) before any batch (step 9, array order), so the child batches find their
   space; the client puts child batches before parent batches; request limits as stated
   together in S-9.3: 1..=4096 entries, 0..=256 batches, at most 33,554,432 bytes of
   encoded `KeyringAppend` (C-8.5); no `expect` entry for the space being created.
   `check_manifest_ref` accepts the child's references to manifests live in the parent
   (same owner, signer a member of both). `EpochBody.wraps` may be empty and is validated
   against the non-inherited member set (S-9.3.1). Pages and the `CheckpointRoot` of the
   child are uploaded and their edges registered under the parent's paths before the
   commit, and the child's `checkpoint` rule finds them in `mstate[owner, manifest_id]`.
7. `chunks/read` serves the manifest's own chunk (SI-8); a checkpoint entry makes its
   `CheckpointRoot` live, and a manifest that is an edge target of a live manifest is live
   and readable in the space, transitively (SI-9, prolly-tree.md PT-4.3).
8. Test support exactly as server.md S-16 defines it (`fsync_server::testing`):
   `TestServer::start(TestOptions)` on `127.0.0.1:0` (`url`/`origin()`);
   `TestServer.clock: Arc<OffsetClock>` (system time plus an atomic offset, `advance(d)`,
   implements the server `Clock`), which every Clock-dependent rule reads and which the
   E2E `TestClock`s share (C-20.1); the `Date` response header is set from that `Clock`;
   `issue_id_token(email)`; `run_maintenance_once()`; `set_account_quota(account,
   bytes)`; `set_namespace_policy(ns, manifest_json)`; `blob_count()`.
13. Every rule the client treats as tamper is enforced by the server before commit through
   proto's shared validators (server.md S-9.2/S-9.3.1 checklist): every encoding.md L1
   rule (including `version_id` recomputation, kind/`plain` consistency, `len(ct)` a
   multiple of 256, suite equality, `first_epoch = 0` for inherited records, `ParentWrap`
   `mount_key_id = ids::mount_key_id(mount_public)`), and the server-checkable E-6.4 L2
   rules (removal run immediately followed by one epoch; epoch recipients, possibly none,
   equal to the non-inherited members with matching `key_id`/`key_gen`; bridge recipients
   equal to the non-inherited members with `first_epoch < epoch`; `parent_wrap` and
   `HistoryBridge.parent_wrap` presence; non-null `mount_public` in every epoch that ends a
   removal run and every epoch with a `HistoryBridge`, K4; history-less `MemberAdd`
   classified by `wraps = []` and followed by its bridge epoch, K9). Otherwise a buggy writer could fault every client of
   a space. Every op in a batch is in the current epoch (S-9.2 step 7; the client treats a
   served violation as tamper `EpochAtKeyring`, C-9.2 step 3a).
14. `POST /v1/enrollments` rejects a `device_id` that does not match the submitted keys
   (`invalid_request`, S-10.3.5); chain appends get the same check through `AccountState`.
15. `checkpoint` entries: `edges_hash` MUST equal `mstate[owner, manifest_id].edges_hash`
   (S-9.3.1).
9. Link clients may read account chains of the space's members
   (`GET /v1/accounts/{id}/chain` with link auth) so they can verify batches (C-14.6).
10. Reservations: size = sum of chunk ciphertext lengths (SI-19).
11. `Subscribe.keyring_n` = last index the client holds; pushes start after it (SI-4).
   SUBSCRIBE limits per S-11.4: ≤ 1,000 spaces per message, ≤ 10,000 per connection
   (C-15.2 splits and long-polls the excess).
12. Notifications of C-15.5 are sent to every connected device of the accounts concerned.
16. Over-quota rule S-9.5.4: a batch is free (no quota, no allowance charge) if every op is
   a `tombstone` or `objection`, or a `tree` op with `len(ct) == 256` whose `node_tag`
   equals that of a `tombstone` in the same batch (C-10.5 `delete()`, E-22).
17. Links are never inherited (S-9.3.2 propagation for persons and machines only; S-9.3.1
   rejects a genesis link record with `inherited = true`); `link_token` stays one space per
   bearer (C-14.6).
18. S-9.3.1 enforces at commit, with the subject's current `AccountState`, the account-key
   reference rule for genesis members, person/machine `member` adds and changes, and
   `account-key` entries (C-8.2), and, for a genesis with a parent, that
   `GenesisBody.members` is exactly the parent's current person and machine members as
   inherited copies (C-14.2); `invalid_request` otherwise.
19. K4 cites encoding.md's single-space `mount_public` rule and K9 its `MemberAdd`
   classification by `wraps` (C-8.2).

### C-23.6 Shared assumptions on identifiers

`invite_id` is 16 bytes (from `Acceptance`), `key_id` 32 bytes, `device_id` 16 bytes,
`node_id` 16 bytes; all JSON IDs are lowercase hex (API Conventions). `key_id` is stable
across generations (hash of the generation-0 public key, encoding.md E-4), so "holds
`key_id` at its current generation" checks are well defined; crypto.md's
`kem_fingerprint` (formerly `kem_key_id`) is used only inside wrap AD and never by the
client as an identifier.

### C-23.7 Notes for the consistency review (decisions applied here that touch other files)

- **Views (C-3.11, SI-34).** Local construction and encrypted publication
  are implemented. See [architecture](../architecture.md) for the profile
  and [views](../views.md) for the verification choices.
- **Descendant break epochs (C-14.1, C-22 SI-33).** Adopted as a single-space rule
  (encoding.md E-6.4/E-2.9 item 5, enforced by `KeyringState::apply`; server.md K4).
- **Genesis membership copy (C-8.2, C-22 SI-36).** Applied in a deterministic "some prefix
  of the parent's keyring" form on the client; the server checks the exact current set.
- **Over-quota deletes of nodes without versions (C-10.5, C-22 SI-37).** Not free under
  S-9.5.4; accepted as compliant with spec 11.4.
- **`ParentWrap` freshness check (C-8.2, C-22 SI-32).** The monotone, deterministic form is
  adopted by encoding.md E-6.4/E-18.5 in place of "current at the entry's anchor".
- **History-break obligations (C-5.3 item 5, C-14.1).** Recorded durably in table
  `break_duty` in the commit that verifies the break epoch, and resumed on open.
- **Invites created before an admin joined (C-13.4 step 3).** Such admins cannot complete
  secret-bearing invites (no wrap); the client reports them as `completable_here: false`.
  If every admin present at signing time leaves, the invite can only be cancelled and
  re-sent. This follows crypto.md C-20's rule and is accepted.
- **Key-limited members (C-9.7 case 3).** Until the granting admin's post-break checkpoint
  is verified, a member granted access without history cannot apply the space at all. The
  granting client writes it immediately (C-14.1), so the gap is one round trip in practice.

---

## Implementation note client-1: `Error::Unimplemented` during the staged build

The client core is built in two steps. The foundation step (C-0 to C-9, C-15 to C-17)
leaves the public entry points of C-10 to C-14 (objects, paths and the provisional layer,
checkpoints, invitations, membership changes, share links, device revocation,
`Recovery::complete`) and C-9.7 bootstrapping in place with `TODO(C-1x)` markers. They
return `Error::Unimplemented(&'static str)`, a variant added to C-3.10 for this purpose
only. The variant is removed once every C-10 to C-14 entry point is implemented.

## Implementation note client-2: record details fixed by the implementation (C-5.2)

C-5.2 leaves some encodings open; the implementation fixes them as follows (all records are
deterministic CBOR maps with text keys in canonical order):

- `SpaceRecord` gains `pending_docs: [* bstr .size 16]`: `TreeState::pending_documents()`
  (prolly-tree.md PT-9.2 `StateParts.pending_documents`), persisted with `tree_last` so the
  verified tree reloads exactly (C-11.2) and C-12.2 can gate checkpoints on it.
- `SpaceRecord.fault` is the CBOR map `{seq: uint / null, check: tstr, space: bstr .size 16 /
  null, detail: tstr, account: bstr .size 32 / null, keyring_n: uint / null}`; `check` is
  the snake_case name of the `TamperCheck` variant (`head_chain`, `merkle_root`, ...).
- `SpaceRecord.last_ckpt` is set to `{seq: 0, at_ms: <now>, keyring_n: 0}` in the commit that
  first verifies the space's keyring ("time the space was first verified locally", C-12.1).
- Secret data: `"device"` = `{kem: bstr .size 32, sig: bstr .size 32}` (the two seeds);
  `"akey\0" || key_id || u32be(gen)` = the raw 32-byte seed; `"master-pending"` = the UTF-8
  FSMK1 text; `"session"` = `{key: bstr .size 32, token: tstr, offset_ms: int, opened_ms:
  uint, expires_ms: uint}` (`offset_ms` is the C-7.2 clock offset, `opened_ms` the local open
  time for the C-7.3 margin); `"pending-signup"` = `{blob: bstr, idem: tstr, entry: bstr,
  device: {kem, sig}, master: tstr, primary: bstr .size 32}`.
- `meta."enrollment"` gains `expires_ms: uint` (from `EnrollmentCreateResponse.expires_at`).
- `PlainOp.body` of `version`/`rewrap` ops is the payload body encoded with `fk_wrap` set to
  73 zero bytes; C-9.5 step 2 replaces it with the real `SymWrap` before sealing.

## Implementation note client-3: parent-keyring checks without the parent's lock (C-8.2)

The two client-only L2 checks that read a parent `P`'s keyring (mounted genesis membership,
C-22 SI-36; `ParentWrap.mount_public` genuine and non-regressing, C-22 SI-32) use `P`'s
committed view. "Refetch `P`'s keyring once" is done as a scratch verification of the
entries after `P`'s pin, without taking `P`'s mutex and without committing them (`P`'s own
sync pins them); the nested verification does not itself run cross-space checks, so the
recursion is one level. A member that does not hold `P`'s keyring skips both checks, as
C-8.2 allows.

## Implementation note client-4: order of the C-9.2 step 2 work

`log::verify_batch_static` takes a synchronous key closure, while C-6.7 may need a chain
fetch. The client therefore decodes the batch once first (an L1 failure there is reported
exactly as `verify_batch_static` would), checks `keyring_len <= K_v` (else C-9.2 step 2's
keyring fetch), fetches the signer's chain when it is shorter than `L` or does not know the
device, and only then calls `verify_batch_static`, which remains the only signature check.
Proto checks the Merkle root while decoding (encoding.md E-10.2 L1), so `MerkleRoot` is
reported for that decode error and `NonCanonical` for every other one.

## Implementation note client-5: master key ceremony answers (C-6.8)

`ask_groups` is drawn afresh on every `master_key_ceremony()` call (nothing is persisted
but the text); `confirm_master_key` checks every `(index, answer)` pair it is given against
that group and requires at least two distinct groups.

## Implementation note client-6: resumable space creation (C-18.5, C-17.3)

`create_space` commits the local `SpaceRecord`, `SEK_0` and a `meta` row
`"space-create\0" || space_id` = `{body: bstr, idem: tstr, name: tstr}` (the exact
`SpaceCreate` body, its idempotency key and the root name) before `POST /v1/spaces`. An
unknown outcome (C-17.1) keeps the row; it is resumed with the same bytes and key at the
start of `Sync::space`, and of every space-list refresh (`refresh_spaces`), and the row is
deleted in the commit that enqueues the root-name `meta` op (C-18.5 step 7). A definitive
refusal (any problem other than `internal`/`unavailable`) deletes the record, `SEK_0` and
the row, so no followed space with nothing verified is left behind.

## Implementation note client-7: history-break duties without rewrap intents (C-5.3 item 5)

Historical staging note. Client-13 and client-25 describe the completed workflow.

The duty row is written in the commit that verifies a break epoch signed by this device,
and a checkpoint entry at or after the break epoch deletes it, also when both arrive in
the same commit. The rewrap intents themselves (C-14.1) and the resumption of duties at
open are part of the C-14 step; until then a duty stays in state `rewrap` with no
intents and nothing reads it.

## Implementation note client-8: C-9.7 is implemented; what C-12.4 still owns

C-9.7 steps 1–3 and C-12.3 are implemented (this replaces the C-9.7 part of
Implementation note client-1). The client starts from a checkpoint when the log is
truncated below its position (`oldest_seq > seq + 1`, or `seq_truncated`) and, for a
replica that has applied nothing yet (`seq = 0`, no `tree_base`), whenever its first
obtainable epoch is above 0 (case 3). The `CheckpointRoot` object is kept as a `Page`
blob while it is the base (C-5.5 keeps every `Page` blob while any space has a base), and
`load_tree` reopens it with the state hash of the verified checkpoint entry. Two points
are left to C-12.4: when a verified candidate cannot be opened, the client tries the
previous one but does not write an `objection` op; and "mark the space disputed" is the
in-memory `SpaceStatus::Disputed` (with a `CheckpointObjection` event), not a persisted
field. C-9.7 step 4 now also covers reapplication of compatible unsigned
document edits, stale history guards and recovery of blocked drafts.

## Implementation note client-9: sessions are timed in server time (C-7.2, C-7.3, C-7.4)

The C-7.3 refresh rule compares `expires_at` with `now + offset_ms`, and
`SessionSecret.opened_ms` is the server-adjusted open time (this amends the
`"session"` row in Implementation note client-2). `WELCOME.expires` is converted to local
time with the same offset before the run loop schedules the re-HELLO. A re-HELLO on an
open connection sends `HELLO` and handles `CHALLENGE`/`WELCOME` through the run loop's
single `recv()`; pushes that arrive meanwhile are handled as usual. If the old session
expires before `WELCOME`, the loop reconnects.

## Implementation note client-10: master key ceremony groups (C-6.8)

This replaces Implementation note client-5. The two groups are drawn when the ceremony is
first shown and kept in memory (not persisted). `master_key_ceremony()` returns the same
groups until a confirmation fails or the master key text changes. `confirm_master_key`
requires answers to exactly the groups that were asked for. A failed confirmation clears
them, so the next call draws new ones.

## Implementation note client-11: a served keyring tail that ends inside a run (C-8.2)

A removal run, or a history-less `MemberAdd`, is committed atomically with its epoch
(server.md S-9.3 step 8). So a `GET .../keyring` response, which is the server's whole
tail after the pin, must not end in one; if it does, the client reports `KeyringRule`.
A realtime `KEYRING` push may legitimately end inside a run, because backlog pushes are
split at 1,000 entries (S-11.4). It may also start beyond `pin + 1`. In either case the
client reads the whole tail over HTTP instead, where the `KeyringRule` check above
applies. The "not advancing" behaviour remains only for inputs that the client itself
split.

## Implementation note client-native-1: `FileStore` recovery and failure rules (C-19.3)

C-19.3 truncates `kv.log` at the first record that is truncated or fails its check. The
implementation narrows that rule so that a committed record is never dropped silently:

- A record that runs past the end of the file, or that fails its check and ends exactly at
  the end of the file, is a torn final write. The file is truncated there (`sync_all`).
- A record that fails its check while more bytes follow it is corruption in the middle of
  the file. Open returns `StoreError::Corrupt` and leaves the file untouched. A record that
  passes its check but whose payload is not a canonical change list is also `Corrupt`.
- A `kv.log` shorter than 8 bytes that is a prefix of the magic (including an empty file)
  is recreated empty. Any other bad magic is `Corrupt`. A new log is created as
  `kv.log.tmp` (magic, `sync_all`), then renamed, and the directory is fsynced.
- If an append fails (write or `sync_data`), the file is truncated back to its previous
  length before `Io` is returned. If that rollback also fails, the store refuses every
  later commit until it is reopened. Replay then repairs the tail. So no record is ever
  appended after garbage.
- A record lists the net change per key, sorted by `(table, key)`. Deletes of absent keys,
  including those produced by expanding `DeleteRange`, are omitted. A commit with no net
  change writes nothing.
- Before the compaction rename, the old log handle is closed, because Windows cannot
  replace an open file. If the rename fails, the old log is reopened. If reopening also
  fails, the store refuses commits until it is reopened. A compaction failure never fails
  the commit that triggered it. `live_bytes` counts `len(key) + len(value) + 16` per pair.
- `blob_delete` is not fsynced. A lost delete leaves an orphan, which C-5.5 collects.
  `blob_list` ignores names that are not 64 lowercase hex digits under their 2-digit
  prefix directory.

Additions to the C-19 sketch:

- `FileStore::open_with(dir, FileStoreOptions)` exposes the compaction thresholds, with
  defaults of 64 MiB and 4 MiB. `stats()` and `compact_now()` are also added.
- `TransportOptions` holds the connect timeout (10 s, which also bounds the WebSocket
  handshake) and a 512 MiB cap per response body; a larger body is `Broken`. It also
  holds a 64 MiB cap per inbound realtime message. tungstenite's default frame limit is
  16 MiB, but server pushes may be up to about 33.6 MB (server.md S-11.1).
- WebSocket connect errors: I/O, TLS, URL and non-101 HTTP answers are `Unavailable`.
  Every other handshake failure, including a missing or different subprotocol, is
  `Broken`.
- `IdTokenSourceSend` is
  `trait IdTokenSourceSend: Send + 'static { fn id_token(&self, fresh: bool) ->
  LocalBoxFuture<'_, Result<String, HostError>>; }`.
- `NativeHandle::start_with(config, make_host)` builds the host on the client thread.
  `is_running()` and `run_result()` are also added. Dropping every clone stops the thread.
- `native_host(dir)` and `open_native(config, dir)` are convenience constructors.
- `DevIssuerTokens` implements the CLI's `--dev-email`. It runs the dev issuer's
  authorization-code + PKCE flow (server.md S-13.1) without a browser, checks `state`, and
  caches the token until 60 s before its `exp`.
- The CLI adds `--instance`, `--data-dir`, `--namespace` (default `org.fsync.cli`),
  `--space` (default `default`), `--issuer`, `--client-id`, `--label`, `--allow-http`,
  `--no-realtime` and `signup --auto-confirm`.
- Dependencies beyond C-1.2: `base64`, `sha2` (PKCE), `serde_json`, and `clap` with `env`.
  The workspace `tokio` entry already enables `full`.
- `testvectors/client-native.json` has byte-exact `kv.log` files for fixed commit
  sequences, plus replay outcomes for torn, tampered and corrupt files. Its generator is
  `store::vectors::client_native_vectors`, which writes the file when
  `FSYNC_REGEN_VECTORS=1`.

## Implementation note client-native-2: erasing secrets, directory durability, CLI approval (C-19.3, C-19.6)

C-3.2 and C-7.1 rely on deleting a `secrets` row (C-5.1 table 2) as a wipe, but an
append-only `kv.log` keeps the old bytes until compaction. `FileStore` therefore adds these
rules:

- **Secret wipe.** A commit that deletes a `secrets` value or overwrites it with different
  bytes (including through `DeleteRange`) compacts `kv.log` synchronously before `commit`
  returns, using the C-19.3 compaction (tmp file, `sync_all`, rename, directory fsync).
  The compaction runs whatever the size thresholds are. Rewriting a secret with the same
  bytes, and changes to other tables, remain plain appends. Session refreshes and key
  rotations therefore rewrite the log (hourly at most in normal use).
- If that compaction fails, the commit is already durable but `commit` returns `Io`, and
  the store refuses every later commit until it is reopened. During replay, open detects a
  `secrets` value that a later record overwrote or deleted, and compacts before the store
  is usable. If that compaction fails, open returns `Io`. A crash between the commit and
  its wipe is repaired the same way.
- In memory, the replaced or removed `secrets` values, the encoded record of a commit that
  touches `secrets`, the file image read at open, and (on drop) the live `secrets` values
  are zeroized. This is best effort: it does not cover copies the core made, or physical
  remanence on the medium (SSD wear levelling, copy-on-write filesystems, backups taken
  before the wipe).
  This adds the `zeroize` dependency, which is already a workspace dependency.
- **Directory durability.** If the directory fsync after a compaction's rename fails, the
  store records it. The next commit fsyncs the directory again before appending, and fails
  without writing anything if that also fails. Otherwise a commit appended to the new
  inode could be lost if the `kv.log` name reverted to the old inode. Open creates the
  `blobs/` kind and `tmp` directories and fsyncs `blobs/` when it created any of them.
- `kvlog::step` compares the length prefix in `u64`. On 32-bit targets, a prefix near
  `u32::MAX` would otherwise overflow `usize`; such a record is a torn tail.

CLI (C-19.6, spec 4.2):

- `approve [id] [--primary | --own-key] [--yes]` prints the request: enrollment ID,
  label, namespace, client ID and requested key. The key starts from the core's
  `EnrollmentRequest.preselect`, not from the requested key, unless a flag overrides it.
- Interactively, `approve` does not print the code. The person types the code shown on the
  new device (compared without case, spaces or dashes), confirms the fingerprint, and can
  switch between `own` and `primary`. Only then does it approve.
- `--yes`, for scripts, needs an explicit enrollment ID. It prints the code, the
  fingerprint and the chosen key, then approves.
- `decline <id>` declines a request.
- `get` writes through a temporary file with a random name in the destination directory.
  The file is opened with `create_new` and mode 0600 on unix, then renamed.

## Implementation note client-12: keys of local version records (C-5.1, C-10.1 step 6)

Two pending intents may hold a `version` op for the same node at the same op index, so
the C-5.1 key `space_id || node_id || u64be(seq) || u32be(op_index)` with `seq = u64::MAX`
would collide. Local records use `seq = u64::MAX - intent_id` in the key (above every
committed seq, unique per intent); the record's own `seq` field stays `u64::MAX`. Their
`version_idx` rows point at that key. The commit that verifies the intent's batch deletes
the local row (and writes the committed one); cancelling the intent (C-16.5) deletes both
the row and its `version_idx` entry.

## Implementation note client-13: when history-break rewraps are written (C-5.3 item 5)

This replaces Implementation note client-7. The commit that verifies a break epoch signed
by this device writes `break_duty[S, e]` in state `rewrap` (C-5.3 item 1). The rewrap
intents need the verified tree, which the keyring commit does not hold, so they are written
by a separate commit under the same space mutex right after (`membership::run_duties_for`,
called at the end of every catch-up): all rewrap intents of the duty and the duty's move to
`checkpoint` with their IDs, in one commit (`outbox::enqueue_many`). A crash between the
two commits leaves the duty in `rewrap`; it is resumed at open, after every catch-up and
every `TICK_MS`. The `checkpoint` stage writes the checkpoint (C-12.2, ignoring the cadence)
once none of the duty's intents is in the outbox; the verified checkpoint entry deletes the
duty (C-5.3 item 1). A duty of a space where this account can no longer write is deleted;
a `checkpoint` duty without the checkpoint role is deleted.

## Implementation note client-14: the staged build is complete (Implementation note client-1)

C-10 to C-14 are implemented and `Error::Unimplemented` is removed from `Error` (C-3.10).

## Implementation note client-15: checkpoint writing and rebasing with the tree crate API (C-12.2, C-12.4)

- The tree crate offers `TreeState::seal_checkpoint(&mut ChunkingCache, &DedupKey)` (seals
  new pages without changing the state) instead of the `TreeState::checkpoint` named in
  C-11.1/C-12.2. The new pages are stored as `Page` blobs before upload.
- Rebasing (C-12.2 step 7, C-12.4 step 3, C-11.2 "Rebase") is one procedure for this
  device's checkpoints and everyone else's: after keyring and log verification, every
  verified checkpoint entry with `base.seq < S2 <= space.seq` (in keyring order) is checked
  (head, fold of `(base.seq, S2]` from `batch_log` onto a fresh state on the current base,
  state hash, `CheckpointRoot` opened under `K_ckpt` of the newest epoch before the entry,
  `edges_hash` of the entry equal to `checkpoint::edges(cp).1`, `verify_incremental`). A
  verified one becomes the base and the tail `(S2, space.seq]` is folded onto it; the commit
  holds `tree_base`, the replaced overlay rows, `tree_last` and the deletion of `batch_log`
  rows `<= S2`. A false one is objected to (C-12.4 step 3). No verdict (keys or log range
  missing, caller preconditions) leaves the entry for a later pass.
- `Space::checkpoint_now` always writes a checkpoint at the verified position, also when no
  batch arrived since the last one.

## Implementation note client-16: public API details fixed by the implementation (C-3)

- Additions: `Space::remove_link(MemberId)` (C-14.6 step 6), `Space::set_role(AccountId,
  Role)` (spec 7.3 `member` change, propagated to inherited copies; promoting to admin sets
  `checkpointer`), `Space::invite_link(InviteId)` (C-13.1 step 3), `Node::space()`,
  `Node::kind()`, `ReadStream::read_to_end()`.
- `LinkSpace` (C-14.6 step 5) has private fields and the methods `space_id()`, `sync()`,
  `list(path)`, `node(path) -> Option<NodeId>`, `read(path, range)`, `read_all(path)`.
- `SyncPolicy.cache_limit_bytes` (default 1 GiB) is the C-5.5 "config" limit.
- `NewAccountWarning` gains `safety_number` (C-13.4 step 4).
- `complete_invite(id, false)` applies the C-13.4 policy (and emits
  `InviteAwaitingConfirmation` when it waits); `Always` still completes a secret-bearing
  invitation only with a verified MAC (C-13.4 "no policy overrides step 3").
- Writes by an account whose role cannot write (reader) are refused locally with
  `InvalidArgument` instead of being queued for a certain `not_writer`.
- Paths (C-11.5): `Space::put`/`mkdir` below a mount write in the child space; a `Tx` never
  crosses a mount (one intent is one batch of one space); `node(path)` that reaches a mount
  of a space this client does not follow returns the mount node only when it is the last
  component; `share(path)` of a node inside a mounted child promotes within that child.

## Implementation note client-17: promotion details (C-14.2)

- A subtree containing another mount still fails with `InvalidArgument`
  because the existing child's genesis names its original parent. A
  document can now become the child root, and a promoted folder may
  contain documents. The child starts with fresh histories reconstructed
  from visible content. Devices processing the parent move can retain
  [private versions](../document-checkpoints.md#promoting-a-document-or-folder).
- The promotion batches take the parent's next `device_seq` values, so the parent's outbox
  must have no signed and unverified intent; the client flushes it first.
- No `own_batch` rows are written for promotion batches; after success the parent's
  `device_seq` advances by the number of parent batches and the new child record starts at
  the number of child batches, and log verification settles them like batches of a restored
  store (C-9.2 step 8).
- A fresh replica of a promoted space needs a checkpoint because the log omits the
  initial directory structure (PT-8.7). When the replica can read the whole log from
  epoch zero and the undisputed sequence-zero checkpoint is available, it starts
  there and replays every version. If the log was cut, access starts later, or that
  checkpoint is unavailable, it uses the normal C-9.7 checkpoint selection. A
  checkpoint alone gives current heads, not a complete file history. On a cold
  pull, process known parents before children. Wait for the current epoch
  before choosing a starting checkpoint. The keys from an earlier direct grant
  can give a misleading history limit while a parent is still loading.

## Implementation note client-18: revocation scope and admin rotations (C-14.4)

- `account-key` entries go to every followed space whose record for this account (direct
  or inherited) names a rotated key; the epoch rotation is added where this account is a
  direct admin, together with every mounted descendant (C-14.3 without the removal).
- A primary rotation rewraps each recoverable key with a verified local
  copy or its current `wrapped_to_primary`. If neither opens, keep the
  opaque copy so removal can finish and report the missing key in
  `RevokeOutcome.unrecoverable`. A direct holder can repair it.
- The C-14.4 step 5 rotations scheduled after another member's `account-key` entry are kept
  in memory with a uniform delay in `[0, 60 s)`; a restart before they run drops them
  (spec 7.3 says SHOULD).

## Implementation note client-19: read and cache details (C-10.4, C-10.6)

- C-10.4 step 4: a chunk is fetched whole when the read needs all of it or more than half
  of the requested range comes from it; otherwise its `first..=last` segments. Sub-manifests
  are fetched in groups of 256 per `chunks/read`.
- C-10.6: at open the client reads the size of every `Cache` blob once (in `blob_list`
  order) to start the LRU, then evicts beyond the limit.

## Implementation note client-20: review fixes (C-10.4, C-13.4, C-14.5, spec 7.2)

- C-10.4 step 4: a `chunks/read` names each distinct `chunk_id` once. A chunk referenced by
  several spans of one group (repeated content) is fetched as segments only when every span
  wants the same `first..=last` range, else whole; every span of it is served from that one
  verified fetch.
- C-13.4 step 2: the admin always fetches the invitee's chain (resuming from the pin with
  the C-6.2 checks) before the device and signature checks, so a device enrolled or key
  rotated after an earlier pin is not reported as a substitution; `key_gen` and
  `chain_len` come from the refreshed chain.
- C-14.5: the keyring request builder recomputes the descendant set (and the space mutexes
  it takes) on every attempt, so the space learned by the `invalid_request` omission
  refresh is in the rebuilt request. Faulted descendants are part of the set, so a change
  on their parent fails early with `SpaceFaulted(descendant)` instead of sending a request
  the server must reject.
- Spec 7.2: `set_role` sets `checkpointer = true` for admins, `false` for readers and for an
  admin demoted to writer (the role was implied, not chosen), and keeps the flag on a
  writer→writer change; inherited copies take the same value.

## Implementation note e2e-1: whole chunks versus segments on reads (C-10.4 step 4, C-20.3 E-10)

C-10.4 step 4 fetches a chunk whole "when the chunk overlaps more than half the requested
range", which makes every read that falls inside one chunk (C-20.3 E-10: 100 bytes at
1 MiB) fetch the whole chunk, contradicting E-10 ("fetches segments only") and the purpose
of segment reads. The implementation fetches a chunk whole when the read needs more than
half of **the chunk** (`take * 2 > chunk_len`, which includes the whole-chunk case), and
its `first..=last` segments otherwise. Implementation note client-20 (one entry per
distinct chunk) is unchanged.

## Implementation note e2e-2: `bad_device_seq` after a restored store (C-17.4, C-9.2 step 8)

C-17.4 handles `bad_device_seq` by fetching the log first and re-signing above
`problem.seq` only afterwards. When the local store was restored from an older copy
(C-20.3 E-29), the intent's `own_batch` row names the same `device_seq` as a batch this
device signed before the restore; fetching the log first makes C-9.2 step 8 report
`DeviceSeqCollision` against a genuine batch. Because the server replays a byte-identical
batch before any `device_seq` check (server.md S-9.2 step 3, C-22 SI-25), `bad_device_seq`
with `problem.seq >= signed.device_seq` proves the batch the server holds at that
`device_seq` is not this intent's. The client therefore un-signs first (deleting the stale
`own_batch` row, `space.device_seq = problem.seq`), then catches up (step 8's "no
`own_batch` row" branch adopts the newer batches) and re-signs. The other branches are
unchanged.

## Implementation note e2e-3: T-05's second finding (C-20.4, C-9.4)

C-20.4 T-05 expects `NotExtending` when C is restarted with the rules off after the
`SeenHead` finding. By then writer A has appended past the forked pin, so the real log
serves a record at `space.seq + 1` that does not chain from the pinned (forked) head, which
C-9.4 classifies as `HeadChain`; `NotExtending` is reserved for a record or summary at a
seq `<= space.seq`. The E2E test accepts either check for that second finding (both mean
"the real log does not extend the pin").

## Implementation note e2e-4: `BATCHES` pushes are verified from their bytes (C-15.2 step 3, C-20.4 T-01b)

C-15.2 step 3 drops the connection on any frame that fails to decode. Decoding a whole
`BATCHES` message strictly includes decoding every batch, whose L1 rules (Merkle root,
canonical encoding) belong to C-9.2, so a forged batch in a push was treated as a framing
error and silently replaced by the HTTP catch-up, and T-01b could never report
`MerkleRoot`. The client now decodes a `BATCHES` frame's envelope (`{records: [*
[seq, head, batch]], space_id}`) strictly but keeps each batch's bytes undecoded and passes
them to C-9.2 exactly as served, like a `GET .../log` page. Envelope errors still drop the
connection; batch errors are tamper findings.

## Implementation note e2e-5: device validity uses the batch's `keyring_len` (C-6.7, C-20.4 T-12)

C-6.7 computes `L(A, k)` at "the verifier's view"; the client uses `k = batch.keyring_len`
(deterministic for every verifier, spec 6.8). A batch pre-signed by a device before its
removal therefore stays device-valid at its own `keyring_len` and is rejected by the anchor
rule (`KeyringAnchor`, as in T-10) when served after the `account-key` entry. T-12 checks
`DeviceNotValid` with a batch from the removed device's key that claims the keyring after
the `account-key` entry (`L` greater than the removal index), the case C-6.7 step 3 covers.

## Implementation note e2e-6: client fixes and one addition found by the E2E tests (C-20)

The E2E pass changed the client core as follows; each item is covered by the scenario
named.

- One outbox worker per space (`SpaceCell.outbox` lock, C-16.3): `run()` and `flush()`
  could interleave on one intent and spin forever (all scenarios).
- `create_space` and the resumption of pending creations (Implementation note client-6)
  are serialized, so a space-list refresh no longer re-sends an in-flight creation and
  enqueues the root name twice (E-09).
- A space followed outside the run loop (created, found by name, listed) wakes the loop,
  which subscribes or long-polls it (C-15.1; E-28).
- On every (re)connection and space-list refresh the loop completes accepted invitations
  (C-13.4 trigger "on each space-list refresh"; a `NOTIFY` sent while disconnected is lost;
  E-12, E-24).
- After records arrive by push or long poll, the checkpoint cadence (C-12.1 "evaluated after
  each verified commit") and a pending history-break checkpoint (C-14.1 "immediately") are
  run, not only every `TICK_MS`; `flush()` also evaluates the cadence and due C-14.4 step 5
  rotations (E-13, E-20, E-25).
- `wrong_region` on log fetches stores the override and repeats (C-17.4 "any space call";
  E-26).
- `POST .../lease` is sent without a body (API reference; E-16).
- Cancelling a signed and definitively rejected intent gives its `device_seq` back, like
  re-signing does (C-16.5; E-22).
- After a reset took effect, `unauthorized` on the own chain with a valid ID token wipes the
  identity (C-18.11; E-07).
- `complete_pending` catches a space up first when an accepted invitation's entry is not in
  its verified keyring yet (C-13.4 step 1).
- Addition: `Space::set_writer_limit(account, Option<u64>)` (spec 7.3 "An admin MAY set a
  per-writer byte limit in the writer's `member` keyring entry"), a `member` change copied to
  inherited records like `set_role` (E-22).

## Implementation note e2e-7: E-20 advances 91 days, not 8 (C-20.3, server.md S-9.7.2)

C-20.3 E-20 advances 8 days and expects both truncation and a `seq_truncated` stale device.
Server.md S-9.7.2 bounds truncation by `dev_floor`, the lowest position presented within
90 days by a device of a current member, so the stale offline device itself holds the log
for 90 days. The test advances 91 days (past the 7-day checkpoint window and the 90-day
position hold). The stale device then learns the truncation from the summary's
`oldest_seq` (C-9.7) or from `seq_truncated`, depending on which request it makes first;
the test accepts either and checks that it loaded a checkpoint and that its pending op
committed.

## Implementation note e2e-8: `bad_device_seq` decided by the log's bytes (C-17.4, C-9.2 step 8)

This replaces Implementation note e2e-2, which un-signed before catching up on the server's
word alone: a server that commits a batch and still answers `bad_device_seq` with
`problem.seq >= device_seq` made the client adopt its own committed batch, re-sign the
intent at `device_seq + 1` and commit its ops twice. The client now catches up first, as
C-17.4 says. Reopened roots and mounted children also check the log through the reported
tip before their first signature. A newly created root starts empty.

An exact match for `own_batch` means the write committed, even after a refused request.
A different verified batch from the same device can come from before a restore. When
the matching signed intent is still waiting for a reply, verification stops at that
record and the outbox retries the same bytes. This works across a restart or failed
recovery pull. During a retry, the client accepts the different batch on a definite
`bad_device_seq` with a high enough sequence, or after a `stale_keyring` refusal
and verification of the newer keyring. The server checks the keyring first.

The commit which accepts the earlier write also puts the displaced intent back in
the queue. It receives a fresh signature after the rest of the log arrives. A
durable refusal such as `not_writer` can also precede the sequence check.
If the exact signed intent is blocked, a different verified batch at that
sequence releases the signature in the same commit. The intent stays blocked
until the user retries or discards it. Without a matching signed intent, or
if the server confirmed the conflicting write, the client still reports
`DeviceSeqCollision`.

## Implementation note e2e-9: `Node::at` of a version behind an unopenable epoch (C-3.6, C-20.3 E-13)

A member that joined without history bootstraps from a checkpoint in its first epoch and
never holds the op of an earlier version, so `at(v)` could only answer `NotFound`, while
C-20.3 E-13 requires `KeyUnavailable`. `at(v)` returns `KeyUnavailable` when `v` is not a
known version but is a parent of one, and this member's first obtainable epoch is above 0
(or none); otherwise `NotFound`.

## Implementation note e2e-10: bounds on `wrong_region` (C-17.4)

`wrong_region` stores the override and repeats at most once per catch-up (a second one
fails the catch-up with `Protocol`) and once per outbox flush (a second one waits for
backoff); a long poll redirected twice in a row waits for backoff before re-polling, so a
server alternating between two bases cannot spin the client. The override must be
`https://` (or `http://` with `allow_http`), the instance URL rule, since it receives
session-authenticated requests. `Space::set_writer_limit` (Implementation note e2e-6)
refuses to set a limit on a member whose role is not `writer` (`InvalidArgument`);
removing one (`None`) is allowed for any non-owner.

## Implementation note client-native-3: blob directory durability after a failed fsync (C-2.4, C-19.3)

Implementation note client-native-2 fsyncs `blobs/<kind>` only when a put created the
prefix directory `blobs/<kind>/<hh>`, and treats a blob already present as stored. Both
miss a put whose fsync failed: the next put into that prefix, or of that blob, would be
acknowledged while the prefix directory's entry, or the blob's, may still be lost on a
power failure, after the host committed a row that references the blob. `FileStore`
therefore keeps a per-process bitset of prefixes known to be durable (256 per kind, as the
server's `FsBlobStore` does for its fan-out directories). Until a prefix's bit is set,
every put into it fsyncs `blobs/<kind>` (after creating the prefix if needed), and a put
that finds its blob already present fsyncs the prefix directory and `blobs/<kind>` before
it returns. The bit is set only after these fsyncs, and the prefix directory's fsync after
a rename, have succeeded. It is cleared when a put fails after its rename. Open fsyncs
`blobs/` every time, not only when it created a kind directory.

## Implementation note client-21: final review fixes (C-5, C-8.1, C-10, C-13.1, C-14.4, C-15, C-16.5, C-21)

- **C-14.4 is resumable and covers every space of the account (ROB-1, SEC-3).**
  Only a primary key holder may request removal of another device. The client
  checks this before storing a request. Older builds could queue a refused
  removal. A device without that key discards the request, including when
  it gains its first primary grant by pairing. Refreshing the list of
  devices can show approval before the browser finishes pairing. The
  browser still refuses removals until that final step. The first browser
  on a server-readable account already holds the primary key. It can remove
  devices before the recovery ceremony, but it cannot yet approve a
  pairing request. An app can still rotate its own key.
  Before the first `remove-device`, a `meta."revoke-duty"` row `{devices, put_blob, primary_gen}` is
  written (merged with one still pending). Steps 1–4 are then derived from verified state, so
  re-running them finishes an interrupted revocation: step 1 skips devices already removed;
  step 2 rotates every key a duty device still holds at its current generation; step 3 is
  owed while `put_blob` is set and the primary generation is above `primary_gen`; step 4
  pages `GET /v1/spaces` **without** a namespace filter, verifies each keyring (a space
  outside the followed set gets an unfollowed `space` row), and posts an `account-key`
  entry {current generation and public, `chain_len` = own chain length} wherever this
  account's record names an older generation of a key this device holds, or a
  `chain_len` at which a removed device is still valid (C-6.7); where the generation
  changed and the account is a direct admin, the request also rotates the epoch (C-14.3
  without the removal). Failing spaces are skipped and the walk continues; the duty is
  deleted only when every space succeeded, and the first transient error (C-17.4) is
  returned. `periodic()` and `flush()` resume a pending duty. This replaces the first
  bullet of Implementation note client-18.
- **Holdings follow the chain (C-6.3).** Every verified fetch of this account's own chain
  unwraps new grants to this device, so the other holders of a rotated key open the epochs
  wrapped to the new generation without waiting for an `own_chain` call.
- **C-14.4 step 5 rotations are durable (SEC-5).** The commit that verifies another
  member's `account-key` entry `n` writes `meta."rotation\0" || space_id || u32be(n)` =
  due time. A row is deleted once the rotation succeeds, once a later epoch entry is
  verified (any admin's rotation satisfies it), or when this device can no longer do it
  (not admin, faulted, gone); a transient failure keeps it. This replaces the last
  bullet of Implementation note client-18.
- **Served pages (SPEC-1).** `GET .../keyring` and `GET .../chain` return at most 10,000
  entries (server.md S-10.5.4 "client repeats"): a response of `SERVED_PAGE_MAX` entries is
  followed by another request after its last entry; only the final, short response ends
  the tail. The settled prefix of each page is committed as it arrives and an unsettled tail
  is carried to the next page. The `KeyringRule` check of Implementation note client-11
  applies to the final response only; this replaces client-11's "whole tail" wording.
- **Cursor-paged lists (SPEC-2).** `GET /v1/spaces/{id}/invites`, `GET /v1/me/invites` and
  `GET /v1/enrollments` send `limit=1000` and follow `next` (API "Pagination").
- **C-13.1 input checks (INT-2).** Before anything is signed: the email has 3..=254 bytes
  and exactly one `@`; `expires_in_ms` is in `(0, 90 days]` (`MAX_INVITE_LIFETIME`, the
  server's `(now, now + 90 days]` rule), else `InvalidArgument`. `expires` is computed in
  server time (C-7.2 offset), capped one minute under the maximum for the offset's error.
- **C-15.2 / C-15.4 polls (ROB-3, ROB-4).** A failed long poll is re-armed after a delay
  slept inside its own future: `Retry-After` when present, else the C-17.2 backoff;
  `not_member`/`not_found` also refresh the space list; `seq_truncated` catches up (C-9.7).
  Polled spaces beyond the realtime subscription cap get the same handling. In realtime
  mode the outbox flush runs as its own future next to the receive path (at most one at a
  time), so PINGs, keepalives and pushes are served during uploads.
- **C-16.5 cancel during an upload (ROB-2).** The worker re-reads the intent under the space
  mutex before every write of it; an intent cancelled while its uploads ran is never put
  back (no `ready`, no `blocked`), the job rows it may have rewritten and their unreferenced
  `Pending` blobs are removed, and `save_job` stops (`NotFound`) once the job row is gone.
- **Costs (PORT-2..PORT-7).** The stage's fork becomes the provisional layer after its
  commit (C-11.2) unless the layer changed meanwhile, and enqueuing updates the status
  counts without an outbox scan. `Cache` blob sizes are `meta."cache\0" || chunk_id` rows
  written with the blob and deleted on eviction; opening reads them instead of the blobs
  (a blob without a row is read once; a row without a blob is dropped) (C-5.5, C-10.6,
  replaces the second bullet of Implementation note client-19). Committed chunks move to
  `Cache` after one scan of the remaining jobs. `put` and `Node::write` chunk the host
  source before taking the space mutex under the newest epoch (C-10.1 step 3); if the epoch
  changed before the stage runs, the object is chunked again from its local `Pending` blobs
  and the old containers are deleted. Streaming reads group at most `READ_GROUP_MAX`
  ciphertext per `chunks/read` (32 MiB native, 8 MiB wasm32; amends C-10.4 step 4) and drop
  each container after its last span. Checkpoint uploads borrow page ciphertexts.
- **C-21 additions (PORT-1).** W-6 `public_path_against_fake_server` (the in-memory fake
  server and `TestClock`: `Host::new`, `Sync::open`, sign-up, a space, a streamed 2.5 MB
  `put`, `flush`, a second device enrolled with the primary key, whole and ranged reads)
  and W-7 `run_alongside_api_then_shutdown` (`Sync::run()` next to API work, then
  `shutdown()`).

## Implementation note client-22: integration follow-ups (C-9.2 step 2, C-8.1, C-6.2)

- C-9.2 step 2 (spec 6.5 step 2) also requires the batch's device to hold the account key
  named by its account's member record at `keyring_len`, at that record's `key_gen` or a
  later generation (proto `KeyringState::member_signer_key` with `AtMinChainLen`). When
  the pinned chain shows no such grant, the chain is refetched once (a later `grant-key`
  may add it); still not held → `DeviceNotValid`. A signer that is not a member at
  `keyring_len` names no key; it skips this check and fails step 3 (`RoleAtKeyring`).
  Test: `log::tests::keyless_device_cannot_sign_batch`.
- **Served pages end with an empty response (amends the SPEC-1 bullet of client-21).** The
  server may stop a `GET .../keyring` or `GET .../chain` response early, before 16 MiB
  (server.md implementation note server-review-1), so a short response is not the end:
  the client asks again with `after` = the last entry's `n` after every non-empty
  response, and only an empty response ends the tail (the `KeyringRule` check for a
  pending removal run applies then). A response whose last `n` does not exceed `after` is
  `NonCanonical`. Fetching a pinned prefix with nothing new thus costs two requests.
- **The realtime flush is polled while a tick is handled (amends the ROB-4 part of
  client-21).** The outbox flush of the realtime loop is a future polled only by that
  loop. A tick handler that waited on a lock the flush held (a `BATCHES` push taking the
  space mutex while the flush's post-append catch-up held it) deadlocked the space, and
  later `flush()` calls waited forever on its outbox lock (e2e
  `checkpoints::quota_and_writer_limits`). Every tick is now handled in a `select` with the
  running flush; a flush that ends meanwhile is recorded as `Tick::Flushed` would be.
- **`flush()` ends at a blocked queue (C-3.1, C-16.4).** `flush()` also returns once every
  space's outbox worker stopped empty or at a blocked first intent, even when intents
  queued behind it keep `pending_batches` above the blocked count; before, it spun 64
  rounds and failed with "flush did not converge". Test:
  `objects::tests::flush_ends_with_intents_behind_a_blocked_one`.

## Implementation note client-23 (Drive checkpoints and returning devices)

`SyncPolicy::compact_pages` defaults to false. The [web adapter](../../../crates/fsync-web/src/drive.rs)
opts in for `org.fsync.drive`. The reader understands both formats. Encountering
a newer compact page version does not establish a faulty checkpoint and must
not cause an objection.

A device that can read the retained log suffix can still need pages of a
released tree base. The [checkpoint reader](../../../crates/fsync-client/src/checkpoint.rs)
checks the retained checkpoints and replaces a missing base before replay.
A returning member may lack access to changes between two grants. The
client still verifies each retained batch from the pinned head through
the replacement checkpoint. It can skip an unreadable payload only before
a verified history break (C-9.7), while it has the current key and a
matching grant. It must decode its own pending writes to settle them.
A missing batch stops replacement and leaves the old position intact.

An idle replica may reuse a positive retention result in memory for up to
30 seconds, keyed by the base, head, first retained sequence and keyring
length. A remote page fetch invalidates the result. Run `./drive.sh proof`
to exercise both a fresh device and a returning one through truncation.

The [browser design](../drive.md) describes single-writer ownership,
recovery, staged file export and the limits of local storage.

## Implementation note client-24 (resuming account and root creation)

Signup persists the random 16-byte value from C-17.3 as a hex seed in
`PendingSignup.idem`. The server binds an idempotency key to the exact
request body for 24 hours. A fresh login changes the ID token in the JSON
body of `POST /v1/accounts`. Sending the previous key with that new body
would block recovery after a lost response.

The [client](../../../crates/fsync-client/src/api/mod.rs) uses the first
16 bytes of `H("fsync signup request v1", hex_seed || json_body)` in
lowercase hex as the request key. The seed is the same fixed 32 ASCII
characters across restarts. Repeating the exact JSON sends the same key.
Logging in again can change that key while preserving the original signed
genesis, master blob and device. This keeps the pending record format
unchanged and avoids persisting a login token. The server authenticates
every request and recognizes the [same account genesis](../../../crates/fsync-server/src/domain/accounts.rs)
even if no cached response applies.

A named space lookup waits for earlier named lookups in the same client.
If completing a pending creation for that name fails, lookup propagates
the error. A root whose creation response went missing can exist on the
server before its encrypted name is committed. Creating another root here
would split the drive. Background refreshes can continue following other
spaces while a creation is pending.

## Implementation note client-25 (current SDK and replay rules)

The [coverage guide](../api-coverage.md) links the §13 methods, the 40
reference calls and the corresponding integration tests. This note supersedes
the original milestone exclusions. The following conventions affect readers
and writers even when they use only part of the SDK.

### Application definitions and files

- An application registers [metadata schemas](../typed-metadata.md) and
  [view definitions](../views.md) on each replica. A schema's name, version
  and deterministic field fingerprint identify the record. Required fields
  must survive the complete patch. A typed write stages the field changes and
  revision marker together. Strict inspection reports malformed values,
  missing fields and incompatible revisions. Raw metadata keeps its normal
  log ordering. A raw writer can still create an invalid typed record.
- A view subscription observes the provisional replica. Publication requires
  a verified position and write permission. Publish encrypted Prolly pages,
  a signed `view` announcement and the `fsync.view.<name_tag>` descriptor in
  root metadata. Only the announcement and descriptor share the signed batch.
  A preferred range read samples entries and trusts the writer for omissions.
  Use `ViewRead::Verify` to rebuild and compare the full root. A stale,
  incompatible or damaged publication falls back to a local build.
- [Pinning](../offline.md) follows stable IDs for the current winning file,
  document or folder subtree. Selecting a whole space stops at child mounts.
  A replacement index is published locally only after a successful capture.
  A failed refresh keeps the last complete index and reports the failure.
  Pin settings never become space operations. A fresh Drive login still
  needs the server.

### Document edits and signed snapshots

The [document engine](../../../crates/fsync-document/src/lib.rs) accepts
one advancing Loro peer per update. The previous owner must match the signer
and the first counter must equal that peer's exclusive frontier. Check these
claims before import. Count the [portable cost](../documents.md#limits-and-checks)
of the encoded operations before the engine reads them. Use a fresh engine and
verify the resulting vector, dependencies, containers and visible values.
Only limits that are the same on every device decide validity. Reaching the
engine's 512 MiB memory budget or an engine panic is a local error that stops
the fold, never an invalid op.
The engine runs in process. Updates and canonical state each fit in 512 KiB.
A complete serialized snapshot fits in 4,000,000 bytes.

Commit accepted replicas atomically with the log and verified tree. Scratch
checkpoint verification discards its candidate rows. A document snapshot
has a fresh file key and no child edges. Its signed reference binds the
node, covered sequence and digest. A [named version](../documents.md)
stores its own snapshot and an encrypted `fsync.document.tag.<name>` record
in one signed batch. Restoring a name creates a new edit.

At a [grant without history](../document-checkpoints.md), restart live
documents from visible contents before the first post-anchor batch, including
promoted document roots. Drop shared tag descriptors and hidden histories.
Earlier labels can remain in local table 28 on devices applying the transition.
Those archives are absent from the checkpoint and can be lost with that
device. Ordinary epoch rotation keeps document history. Promotion also
starts a new history in the child and can leave a private archive on
devices following the parent move.

[Live messages](../live.md) do not establish authorship. A space member can
produce another member's provisional MAC. Preserve the counter high-water
mark across reconnects and restarts. Only a durable signed batch can advance
the document or authorize a persistent change.

### Application logs, objects and SQL

The [signed cursor](../streams.md) reads retained raw batches. Its checkpoint
floor is independent of the latest grant without history. Named streams
preserve logical application events across raw log pruning using an encrypted
journal in the tree (PT-5.1). Compaction replaces a verified prefix within a
single stream, version and sharing period. A reader replays the greatest
covered prefix and the later events, including edits concurrent with
publication. App-defined reducer code runs on the client.

Each event occupies one signed batch, with up to 64 fragments of 15 KiB.
Large entries use a marker and space-wide snapshot reference in that batch.
The SDK limits an entry to 64 MiB. Hidden event objects never enter the
ordinary immutable blob catalogue. A grant reissues current catalogue objects
by manifest ID and leaves past event contents under the older keys.

Use `StreamReader::guarded()` to bind dependent writes to both the sharing
epoch and its anchor. Two changes of membership can share an anchor. Check
the guard when staging and again before publication. A pending ordinary
unguarded change can become visible to new members on reconnect. The
[SQLite adapter](../sqlite-example.md) uses guarded logical transactions.
Use `Database::publish_current` to share visible rows after a grant.
Use `publish_schema` separately to advertise the definition and merge
rules. Neither operation makes a downloaded schema trusted. A migration
creates an independent schema version. The client executes application
SQL, resolves conflicts and exports visible rows to a plaintext database.

### Recovery and maintenance

Preserve a signed batch with an uncertain outcome until its identity is
settled. A stale document edit can become `document_conflict`. A signed
change accepted by the server but ineffective in the folded tree can become
`write_conflict`. A stale guarded stream write becomes `history_changed`.
An unsigned write whose destination was permanently deleted becomes
`destination_discarded`, including dependent creates below a local folder
that could never sync. An ordinary move to Trash stays retryable as
`destination_unreachable`. If a later permanent deletion is verified,
the next flush reclassifies that blocked write. A restore that expired
without staged data becomes `restore_expired`.

On a checkpoint jump, verify the retained extension before installing the
new tree. Match the exact signed batch and save the position, outbox,
version indexes and upload jobs atomically. A superseded file or a draft
whose effect cannot be verified stays exportable. A partial pull cannot
authorize re-signing after a stale keyring or device counter rejection.

If retention removed the entry, the first keyring entry after signing
bounds the possible positions of the write. A complete chain of adjacent
verified heads can identify the accepted batch or rule it out. If the
history cannot establish the outcome, archive the original signature
under `meta` and keep the draft as `confirmation_expired`. A dependent
write whose parent was never published becomes `dependency_unavailable`.
Older clients see unsigned `write_conflict` rows, so Retry cannot replay
these changes. The specific reason lives separately in `meta`. Discard
removes the local draft, reason and any archived signature. Opening the
store collects orphaned hints left by older clients.

Blocked intents stay visible in `Sync::pending_writes`. Entries with
`recovery_only` are excluded from the active projection and let subsequent
changes sync. Retrying leaves them available locally. Export the staged content or recovery
draft before discarding it. A pending tag alone has no standalone edit
draft. Background work can continue even when `Space::flush` reports a
blocked intent.

[Machine registration](../machines.md) gives the service a separate account
and device. Access starts with a signed, expiring grant. A direct grant may
include writer limits and an explicit checkpoint permission for a writer.
The granting replica can maintain a namespace policy on followed roots.
The policy is local, while the resulting membership records are signed.
Administrators remove expired memberships and rotate keys. Historical log
verification never depends on the reader's current time.

## Implementation note client-26 (resuming account operations)

An account operation spans several requests. Each one below saves its state
before the first request and commits its result once, after the last. A
restart derives the missing steps from the signed chain. This amends C-18.2
to C-18.4 and C-3.4 for the client. The protocol and the server are unchanged.

**Self-enrollment (C-18.3) and plaintext sign-in.** The device stays
`pending-enrollment` without a `meta."enrollment"` row until it is in the
chain, holds a key and has opened a session. `AccountStatus` is `NoAccount`
until then. Calling `self_enroll` or `sign_in_plaintext` again reuses the
stored device and adds only what the chain lacks. A device that was removed
meanwhile gets new keys. The server accepts the ID token for `add-key` only
directly after the self-enrollment, so a resumed `add-key` behind another
entry uses the session of the enrolled device. `cancel_enrollment` gives up
an interrupted enrollment. Pairing instead generates new device keys, because
the server refuses a request for an enrolled device. Both can leave the first
device in the account's list, without any data and without its private keys.

**Approval (C-18.2 steps 4 and 8 to 10).** The server's answer ends a request,
never the local clock. Before reporting `Declined` or `Expired` the device
reads the account chain with its ID token. If it is enrolled, it finishes as
approved. If the chain cannot be read, `await_enrollment` tries again (note
client-29) and finally returns the error and keeps the keys. The same rule applies to a plaintext device that waits for the
primary key. The enrollment row and `pending-enrollment` stay until the granted
key is unwrapped, or the device's own key is in the chain. An own key whose
`add-key` reply was lost comes back from its grant in the chain.

**Master key replacement (C-3.4, C-18.4 step 7).** A browser upgrading
from server-readable access must finish pairing locally before it can
replace the master key. If an older client saved a replacement during
pairing, sync waits for pairing to finish before resuming that work.

The secret `"master-replacement"` holds the new FSMK1 text and the `master_public` it
replaces. It is written before the `master-key` entry is sent. The chain then
gives the state:

| Current `master_public` | Next step |
|---|---|
| `replaces` | Append the entry. The old key is still valid. |
| The new key | Upload the blob, then start the ceremony. |
| Any other | Another device replaced it. Drop the saved key. |

One commit moves the text to `"master-pending"`, deletes the replacement and
sets `unconfirmed`. The new key is never shown before the server confirmed the
entry and a blob sealed to it. After the upload the client reads the chain
again, and seals a new blob if the primary or master key changed meanwhile.
`periodic()`, `flush()` and another `replace_master_key` resume the work. A
background resume emits `StatusChanged`, and hosts should then read
`account_status`. Until the first sync after a restart the status is still
`Ready`. `confirm_master_key` is refused while a replacement is unfinished.

`Recovery::complete` saves the replacement before the first `remove-device`. Its
revocation duty now sets `put_blob`, so the old master key keeps recovering the
account until the new entry is committed. This replaces the C-18.4 step 7
exception. An entry that was not committed waits for an unfinished revocation,
because an unconfirmed key stops all space operations. A completion that was
refused before the removal began leaves no replacement.

**Known gaps.**

- An approver that listed the request before it expired can append its entry
  after the new device read the chain and deleted its keys. The account then
  lists a device without keys, which the person removes. A plaintext device
  in the same position keeps its access to readable spaces. It cannot ask for the
  primary key again until it is removed and signs in anew. Closing the gap needs
  the server to reject an approval of an expired request.
- `pending-enrollment` does not say whether a self-enrollment or a recovery was
  interrupted. After a recovery, `recover` enrolls another device. A plaintext
  sign-in or `self_enroll` finishes the first one as `Ready` if the chain grants
  it the primary key.
- Devices that an older client left `Ready` without a key are not repaired.
  Remove and pair them again.
- If the reply to `approve` is lost and the chain cannot be read, the approver
  gets an error. Another attempt says that the device is already enrolled or that
  the request changed. The device list shows the actual result.
- If the account was reset, its chain is `unauthorized` (kind `account_reset`) for the identity.
  `await_enrollment` returns that error until `cancel_enrollment` is called.

## Implementation note client-27 (overlapping grants and early service renewal, C-14.1, C-14.3, C-14.5)

- **Nearest direct grant.** Role, limit and expiry changes and removals update a mounted
  descendant's inherited record only when no space in between holds a direct record of the
  member. Beneath such a nearer grant the record keeps, or is set back to, that grant's
  role, expiry, byte limit and checkpoint permission. A removal still rotates every
  descendant's epoch. See server.md note server-spaces-3 for the server's rules, existing
  data and the case that is not covered.
- **Former members of the parent.** Someone removed from R but still in C holds an old copy
  of R's keyring. If the server refuses to refresh it, the C-8.2 checks of a mounted
  genesis and of parent mount keys do not apply, as for anyone who was never in R (spec
  7.5). They used to report tampering and stop C after R's next rotation. Signatures,
  signer roles and the order of the mount keys still known are checked as before. A server
  could refuse falsely, which only hides a wrong parent key that an admin of C signed.
- **Older servers** require the inherited removal everywhere. Only after such a refusal,
  `remove_member` repeats the request the older way. The member is then removed as asked
  but also loses the descendants of the nearer grant, as before. Role, limit and expiry
  changes are not repeated, since that could raise access. They fail without effect until
  the server is upgraded. Upgrade servers before clients.
- **Early renewal.** `delegate_namespace` with a later expiry extends current direct
  service grants with one `member` change and its inherited copies. The other rights and
  the key reference stay the same. `Maintenance::renewed` lists them.
- A grant is extended only if the new policy includes all of its rights: role, checkpoint
  permission, byte limit and retained history. A broader grant keeps its expiry, and the
  policy replaces it once this replica has removed it as expired. Access can pause in
  between.
- The call stores the keyring index of each grant it saw, under `machine-renewal-v1` in
  `secrets`, together with the policy. Any later change of that grant makes the index
  stale, so a policy never overrides a newer decision by an admin. A lost response or
  restart resumes from the same rows. Older versions of the app ignore them.
- **Partial renewals.** `namespace_coverage` derives the state of every covered root from
  the same decision that maintenance uses, so it stays correct after an error, a restart or
  a later change. Drive shows it with the rule.
- **Expired folder grants.** A direct grant in C hides a wider one in R only until it
  ends. `maintain` then replaces it with an inherited copy of R's grant in one request, also
  in the descendants that followed C. A removal or a renewal of R's grant reaches C from
  then on, which a direct copy of the rights would not. Parents are settled before
  children.
- The replacement rotates without a history break. The signed keyring keeps the wraps that
  C's expired grant had, so a break would not take back any epoch, and it would cost one
  `rewrap` op per node. Nothing older becomes readable: a current-only record in C began
  with a break whose bridge key is wrapped to a mount key of R from before R's grant.
- The walk up from C stops at the first space without a record of the service. An admin
  may have removed it there, so C's expired grant is then removed as before. A manual
  removal in C leaves no record to expire and is never undone.
- If the replacement fails, or an older server refuses it, the expired record stays. It
  gives no access, and the next pass tries again. A device whose account did not register
  the service leaves the record to one that did, because only that account can sign it. An
  admin of C who cannot read R does not see the wider grant and removes the expired one.
- Tests: `membership::tests::inherited_access_follows_the_nearest_direct_grant`,
  `a_former_parent_member_trusts_later_child_entries`,
  `removal_takes_back_rights_an_older_client_copied_too_far`,
  `overlapping_removal_works_on_an_older_server`, and the e2e tests
  `membership::overlapping_grants_keep_the_narrower_access`,
  `machines::active_namespace_policy_can_be_renewed_early`,
  `early_renewal_grants_only_the_requested_rights`,
  `an_interrupted_early_renewal_resumes`, `namespace_coverage_reports_partial_renewals`,
  `an_expired_folder_grant_falls_back_to_the_wider_one`,
  `an_expired_folder_grant_does_not_restore_removed_access`,
  `another_admin_does_not_end_access_that_a_wider_grant_gives` and
  `falling_back_does_not_open_older_history`.
  `drive/tests/service-rules.spec.ts` covers the dialog.

## Implementation note client-28 (nested spaces: failed parent reads, rotation and admins, C-8.2, C-8.5, C-14.3, C-14.4)

- **Failed parent reads.** A child's entry can arrive before the parent epoch it names. A
  failed request for the parent's keyring (offline, `rate_limited`, `unavailable`,
  `internal` or any other error) used to leave the old view in place, so the new key
  looked false and the space was faulted for good. The error is now returned, the entry
  is not accepted, and the next sync verifies it again. The parent is read to its end, as
  in C-8.1, since one response can stop early. A key still missing after a complete read
  is `KeyringRule` as before.
- **Older reports.** A failed request and a real mismatch could leave the
  same report in an older client. An upgrade keeps it. If the host confirms
  the interruption and can reach the parent again, request a manual retry
  with `Sync::clear_fault(child_id)`. See C-9.4. A successful call means
  the client can retry. It does not certify the entry.
- `not_member`, `not_found` and `key_not_held` mean that this device cannot read the
  parent. The checks against the parent's keyring do not apply then (spec 7.5, client-27).
- **Rotating without the parent.** An admin of C who was removed from R keeps an old copy of
  R's keyring. Entries they signed in C named that copy's mount key, and the server refused
  every removal, rotation and grant without history as naming an older parent key. A key
  named by C's newest `ParentWrap` but missing from the local copy of R is newer than the
  copy, and is used instead (C-8.5 rule 2).
- **Deleted mounts.** Deleting C also deletes its subtree (S-9.13). The
  deleting device stops following those spaces in one local commit. It
  keeps its verified copies. A device that missed the deletion checks the
  space itself after a missing response. Only a second `not_found` on that
  space lets it leave the subtree out of a membership change. This hint
  lasts until the space is listed again or the client restarts. A fault,
  a failed connection or a space outside the followed namespace cannot
  establish deletion. The server still checks every active descendant.
- **Admins of nested spaces.** Changing R needs entries signed by an admin in every space
  beneath it that the change reaches, always for a removal or rotation. Under the nearest
  grant rule (client-27) a writer of C who becomes an admin of R could sign none of these.
  `set_role` and the approval of an invitation now refuse to make someone an admin of R
  while they are not, or would not become, an admin of every descendant this device knows.
  The error names the nested space to change first. C's grant is never raised on its own,
  since that is a decision about another space.
- Lowering or ending C's grant of an admin of R stays allowed, and older clients can still
  create the state. Such an admin gets an error that names the space in the way instead of
  `NotAdmin`. Making them an admin of C repairs it.
- Their `account-key` entry is posted without an epoch, as a writer's is. The other admins
  then owe the rotation (C-14.4 step 5). At least the owner can always do it, being an
  admin everywhere. Rotating R alone is never an option, because C would stay readable
  with R's previous mount key.
- The server keeps its rules and does not refuse such a grant, so the refusal depends on
  the client. See spec-issues 7.5-5.
- Tests, all in `membership::tests` unless noted: `a_failed_parent_read_is_not_tampering`,
  `the_whole_parent_keyring_is_read_before_judging_a_child`,
  `a_parent_this_device_cannot_read_does_not_fault_the_child`,
  `a_parent_key_missing_after_a_full_read_faults_the_child`,
  `a_former_parent_member_can_still_administer_the_child`,
  `an_admin_needs_admin_rights_in_every_nested_space`,
  `an_admin_below_admin_rights_in_a_nested_space_leaves_rotations_to_others`, and the e2e
  tests `membership::a_former_parent_member_administers_the_child` and
  `overlapping_grants_keep_the_narrower_access`.

## Implementation note client-29 (waiting for approval and temporary server errors)

- **Temporary errors.** `Error::is_temporary` is true for `Offline`, `internal`,
  `unavailable` and `rate_limited`. They say nothing about the device or its rights. For
  an established device they do not block the local replica: the browser SDK's `begin`
  skips the removal check, and `Sync::open` keeps a discovery document older than 24
  hours. The background loop repeats the check. `unauthorized`, every other refusal,
  failed verification and an unusable discovery document still stop both.
- **The wait survives failures.** `await_enrollment` repeats a poll and the steps after an
  approval while they fail temporarily. Each of these steps can already resume (note
  client-26). It waits 2 s, or as long as `Retry-After` asks up to 60 s. After 15 minutes
  of failures, the lifetime of a request, it returns the last error and keeps the
  request. The limit counts the time since the last `pending` answer, by the clock or by
  the waits, whichever is longer. A clock set back cannot extend it. The account lock is
  free between attempts, so `cancel_enrollment` ends the wait during an outage.
- **Several waiters.** If the request is gone, a waiter reports `Approved` with the actual
  key when the device is `Ready`, and `Declined` otherwise.
- **One open request.** `request_enrollment` returns the stored request if the server says
  that it is pending or approved and the requested key is the same. A second tab used to
  replace it, which made the first code useless. A request that was declined, has expired
  or asked for another key is replaced.
- **Cancel while offline.** A device with server-readable access can withdraw its
  request locally while another device can still approve it. When the user next
  chooses to unlock encrypted spaces, call `request_primary_access`. Show the
  code for `Some(request)` and wait for approval. If the server refuses a new
  request, the client checks the account chain for a grant to this device. Only
  after verifying the grant and opening the current primary key can it complete
  the upgrade and return `None`. A refusal by itself leaves the device locked.
- **Actual access in the browser SDK.** `ready` now has `access`: `primary`, `own` or
  `plaintext`. An approval for the app's own data used to be reported as declined,
  although the device was enrolled and `ready` after a reload. The value comes from the
  verified chain and the unwrapped key (`holds_primary_key`). A server-readable browser
  is `plaintext` even if it created the account and may remove devices, because it cannot
  open encrypted spaces or approve devices before its recovery ceremony.
- **No change of an approved key in place.** The server and the approver refuse a second
  request of an enrolled device, except from a plaintext one. An `own` device is removed
  and enrolled again. Its pending writes can be exported first, and primary holders can
  still read its recoverable data.
- **Approver's choice in the SDK.** `approve(request, key)` takes the person's choice.
  Without it, the call grants the requested key as before, so existing apps keep working.
  Like Drive, it refuses the primary key if the request was for an own key. `decline` is
  new.
- Tests: `testing::flows::approval_wait_*`, `concurrent_approval_waits_share_the_outcome`,
  `stale_discovery_survives_only_temporary_errors`, the e2e test
  `accounts::late_approval_with_own_key_resumes` and `drive/tests/sdk-enrollment.spec.ts`.
