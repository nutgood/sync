# Server design (`fsync-server`), milestone 1

Status: design contract for implementation agents. Normative for the crate `fsync-server`.
Section IDs are `S-<n>[.<m>]`; cite them in code (`// server.md S-9.2 step 7`). "Spec" is
`PROTOCOL.md` sections 1-16; "API" is its "API reference" half
(pages: Conventions, Discovery, Sessions, Accounts, Namespaces, Spaces, Invitations,
Storage, Realtime, Errors). Where this file and the spec disagree, S-17 says why.

Keywords MUST/SHOULD/MAY as in the spec. Everything not marked "proposal" or "assumption"
is decided.

---

## S-0 Scope

The server runs the axum HTTP API, the realtime WebSocket channel and background
workers. It includes a development OIDC issuer, pluggable mailer and namespace
manifest fetcher. The original single-node profile uses SQLite and local files.
[PostgreSQL](../../postgresql.md) also supports local files, NFS and
[S3](../../object-storage.md). Multiple processes require [cluster mode](../../replicas.md)
with PostgreSQL and S3. The development issuer is local to a single process.

Each chunk is one blob in the default region (`min_pack_bytes = 0`). There is no
pack compaction. View ops are stored and relayed like any op. Their manifest
references are honored (S-9.4.6).

Out of scope here (other files own them): CBOR schemas and signing inputs of protocol
structures (`encoding.md`), primitives and context-string constants (`crypto.md`), the
chunk/manifest format (`chunker.md`), Prolly pages (`prolly-tree.md`), client behaviour
(`client.md`).

---

## S-1 Crate layout and dependencies

### S-1.1 Dependencies (exact versions, probed: native build OK)

Workspace deps already present are used with `workspace = true` (`serde`, `serde_json`,
`thiserror`, `hex`, `base64 = 0.22`, `blake3`, `getrandom`, `zeroize`). Server-only deps
to add to `[workspace.dependencies]` (append-only):

| Crate | Version | Features | Use |
| --- | --- | --- | --- |
| `axum` | `0.8.9` | `ws`, `macros` | HTTP + WebSocket |
| `tokio` | `1.54.2` | `full` | runtime |
| `tower` | `0.5.3` | — | layers |
| `tower-http` | `0.7.1` | `cors`, `limit`, `trace` | CORS (browsers/wasm clients), body limits, tracing |
| `http-body-util` | `0.1.5` | — | streaming body for `PUT .../chunks` |
| `bytes` | `1.12.2` | — | |
| `futures-util` | `0.3.34` | — | stream combinators |
| `rusqlite` | `0.44.0` | `bundled` (SQLite 3.55.0) | MetaStore impl |
| `ciborium` | `0.2.2` | — | internal CBOR values (S-4.3) |
| `serde_bytes` | `0.11.19` | — | byte fields in internal values |
| `reqwest` | `0.13.5` | `default-features = false`, `rustls`, `json` | manifest + JWKS fetch |
| `jsonwebtoken` | `12.0.0` | `default-features = false`, `rust_crypto` | ID token verify + dev issuer signing |
| `p256` | `0.14.0` | default (`ecdsa`, `pkcs8`) | dev issuer ES256 key |
| `sha2` | `0.11.3` | — | PKCE S256 only |
| `time` | `0.3.55` | `formatting`, `parsing`, `macros` | RFC 3339 |
| `toml` | `1.2.3` | — | config |
| `clap` | `4.6.10` | `derive` | binary CLI |
| `tracing` | `0.1.45` | — | |
| `tracing-subscriber` | `0.3.24` | `env-filter` | binary only |

Dev-deps: `tokio-tungstenite = 0.30.0` (realtime tests). `ring`/OpenSSL are acceptable
transitively here (server is not portable) but none of the above needs OpenSSL.

Internal deps: `fsync-proto`, `fsync-crypto` (S-18). The server MUST NOT depend on
`fsync-chunk`, `-prolly`, `-tree`, `-client` (it never interprets content). The one
wire-visible piece of chunk-container arithmetic it needs, the segment byte range, lives in
`fsync_proto::storage::segment_byte_range` (S-10.6.5, S-18 K-1).

Cargo features: `testing` (exposes `fsync_server::testing`, S-16; off by default).

### S-1.2 Module layout

```
crates/fsync-server/src/
  lib.rs              pub Server, ServerDeps, re-exports; #![forbid(unsafe_code)]
  main.rs             binary `fsync-server` (S-15.4)
  config.rs           Config (S-15)
  clock.rs            Clock, SystemClock, ManualClock, OffsetClock (S-2.1)
  ids.rs              random opaque ids, hex/b64 helpers, wire time (S-2.2)
  error.rs            ApiError, ErrorCode->HTTP mapping, Problem rendering (S-7.9)
  store/mod.rs        MetaStore, ReadTx, WriteTx, Table, KeyRange, run_read/run_write (S-3)
  store/keys.rs       order-preserving key codec (S-4.1)
  store/tables.rs     row structs + typed get/put helpers per table (S-4.4)
  store/sqlite.rs     SqliteStore (S-5)
  blob/mod.rs         BlobStore trait, BlobKey (S-6)
  blob/fs.rs          FsBlobStore (S-6.2)
  auth/mod.rs         Principal, extractors per auth level (S-7.1)
  auth/request_mac.rs request MAC check (S-7.3)
  auth/idtoken.rs     IdTokenVerifier trait + JWKS impl (S-13.3)
  auth/session.rs     session create/prove/lookup (S-9.11)
  http/mod.rs         router (S-10.0), CORS, limits, fallback
  http/{discovery,sessions,accounts,enrollments,namespaces,spaces,keyring,log,
       invites,storage,realtime}.rs   one file per API page
  domain/state.rs     load/store KeyringState + AccountState snapshots (S-8)
  domain/commit.rs    batch commit (S-9.2)
  domain/keyring.rs   keyring append incl. space creation (S-9.3)
  domain/manifests.rs edges, refcounts, drops, read authorization (S-9.4, S-9.8)
  domain/quota.rs     reservations, usage, over-quota (S-9.5)
  domain/retention.rs retention (S-9.6)
  domain/truncation.rs checkpoints + truncation (S-9.7)
  domain/invites.rs   (S-9.9)
  domain/accounts.rs  chain append side effects, enrollments, reset (S-9.10)
  hub.rs              sequencers, event bus, notifications, connection registry (S-11.6)
  nsmanifest.rs       ManifestFetcher trait, cache, grant verification, effective policy (S-9.12)
  mail.rs             Mailer trait + LogMailer, DirMailer, MemoryMailer (S-14)
  oidc_dev.rs         bundled dev issuer (S-13.1)
  ratelimit.rs        token buckets (S-7.12)
  idempotency.rs      (S-7.10)
  workers.rs          Workers (S-12)
  testing.rs          cfg(feature = "testing") TestServer, OffsetClock re-export, commit_batch (S-16)
```

Rule: `http/*` only parses, authenticates and renders; every state change lives in
`domain/*` and runs inside exactly one `run_write` (S-3.3) unless the section says
otherwise.

### S-1.3 Top-level API

```rust
pub struct ServerDeps {
    pub clock: Arc<dyn Clock>,
    pub meta: Arc<dyn MetaStore>,
    pub blobs: Arc<dyn BlobStore>,
    pub mailer: Arc<dyn Mailer>,
    pub manifests: Arc<dyn ManifestFetcher>,
    pub id_tokens: Arc<dyn IdTokenVerifier>,   // built from config by default
}
impl ServerDeps {
    /// SQLite at <data_dir>/meta.sqlite3, files at <data_dir>/blobs, SystemClock,
    /// mailer from config, HTTPS manifest fetcher, JWKS verifier (+ in-process dev issuer).
    pub async fn from_config(cfg: &Config) -> Result<Self, StartError>;
}
pub struct Server { /* Arc<AppState> */ }
impl Server {
    pub async fn new(cfg: Config, deps: ServerDeps) -> Result<Server, StartError>;
    pub fn router(&self) -> axum::Router;                 // complete app incl. /oidc
    pub fn workers(&self) -> Workers;                     // cheap clone
    /// Binds nothing itself; serves on `listener` until `shutdown` resolves.
    /// Starts the periodic worker scheduler iff cfg.workers.enabled. Polls `shutdown`
    /// from the start, so that it also ends the wait for admission.
    pub async fn serve(self, listener: tokio::net::TcpListener,
                       shutdown: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()>;
}
```

`serve` MUST use `into_make_service_with_connect_info::<SocketAddr>()` (client IP for rate
limits).

With `feature = "testing"`, the `testing` module also exports the in-process commit entry
point `testing::commit_batch` (S-16.1; prolly-tree.md PT-13 S5, PT-11.6 W3) and
`OffsetClock` (S-2.1).

---

## S-2 Runtime conventions

### S-2.1 Clock

```rust
pub type Ms = i64; // unix epoch milliseconds, UTC
pub trait Clock: Send + Sync + 'static { fn now_ms(&self) -> Ms; }
pub struct SystemClock;                       // SystemTime::now()
pub struct ManualClock(AtomicI64);            // unit tests only (no HTTP, no MACs)
impl ManualClock { pub fn new(start: Ms) -> Arc<Self>; pub fn set(&self, t: Ms); pub fn advance(&self, d: std::time::Duration); }
/// E2E/integration tests (feature "testing"): system time + an atomic offset.
pub struct OffsetClock { offset_ms: Arc<AtomicI64> }
impl OffsetClock {
    pub fn new(initial_offset_ms: i64) -> Arc<Self>;
    pub fn advance(&self, d: std::time::Duration);   // offset += d (monotone; never moves back)
    pub fn offset_ms(&self) -> i64;
    pub fn offset_handle(&self) -> Arc<AtomicI64>;   // the same atomic, for client TestClocks
}
impl Clock for OffsetClock { fn now_ms(&self) -> Ms { system_ms() + offset } }
```

`TestServer` (S-16) always uses an `OffsetClock`, never `ManualClock`: a frozen clock would
make request MACs fail the 60 s window (S-7.3) and disagree with the `Date` header that
clients use for skew correction (client.md C-7.2). Because clients share the same offset
atomic, client time and server time move together on `advance`.

Every protocol-relevant time decision (session/lease/reservation/invite/enrollment expiry,
retention, truncation, GC, request-timestamp skew, ID token `exp`, grant expiry) MUST read
`Clock`. Only transport timers (long-poll `wait`, WebSocket keepalive, handshake timeout,
worker scheduling ticks) use `tokio::time`. `DAY = 86_400_000 ms`.

### S-2.2 Identifiers and wire formats

- `Hex`: lowercase hex, exact length (16 B IDs: 32 chars; 32 B: 64 chars). A path or body
  Hex that is not lowercase or has the wrong length is `invalid_request`.
- `B64`: base64url, no padding (`base64::engine::general_purpose::URL_SAFE_NO_PAD`);
  decoding MUST reject padding and non-canonical trailing bits.
- `Time` on the wire: encoding.md E-15.3 — emitted `YYYY-MM-DDTHH:MM:SSZ` (UTC, ms
  truncated toward the past); accepted with an optional 1-9 digit fraction, `Z` only.
  Times inside signed CBOR structures are uint seconds (E-14.2); the server converts with
  `ms = s * 1000`.
- Opaque IDs minted by the server: `<prefix>_<B64 of 16 random bytes>` with prefixes
  `s` (session), `e` (enrollment), `r` (reservation), `l` (lease). Clients treat them as opaque.
- `session_token`: B64 of 32 random bytes (43 chars). Stored only as
  `token_hash = blake3::hash(token_ascii_bytes)`.
- Enrollment `code`: two groups of 4 decimal digits `DDDD-DDDD`, uniform over 10^8
  (rejection-sample a u32 below 4_000_000_000, take mod 10^8, zero-pad).
- Randomness: `getrandom::fill`. Failure is a 500.

### S-2.3 Concurrency model

- One tokio runtime. All MetaStore work runs in `tokio::task::spawn_blocking` (S-3.3).
- **Per-space sequencer (spec 6.4 "SHOULD route through one sequencer").** `Hub` holds a
  `tokio::sync::Mutex<()>` per space (weak map). Any operation that appends to a space's
  log or keyring, or changes its lease, MUST: lock the sequencers of every space it touches
  in ascending `space_id` byte order, run its single write transaction, publish its events
  (S-11.6) and only then release the locks. This yields per-space publication in commit
  order, which the realtime "Order" rule needs.
- **Effects after commit.** A write closure never performs I/O other than the store. It
  returns `(T, Vec<Effect>)`; effects (event publication, notifications, mail, blob file
  deletes, connection kills, worker kicks) run after commit, in order. The transaction and
  its effects run in one task that also owns the sequencer guard
  (`AppState::write_effects_locked`), so a client that disconnects cannot separate them.
  Work that must outlive its request starts with `AppState::detach`. A shutdown waits for
  such tasks within the drain deadline, before it releases admission.
  Because closures may
  be retried (S-3.3), they MUST be free of side effects outside `tx`.
- **Chunk stripe locks.** File stores allocate 16,384 `tokio::sync::Mutex<()>` locks on
  first use, indexed by the low 14 bits of the first two bytes in little-endian order.
  Acquire distinct stripes in ascending order. Hold them across
  "blob file write + transaction" on upload and "transaction + file delete" in GC (S-12.2),
  so a delete can never remove a file a concurrent upload just re-created.

---

## S-3 MetaStore trait (spec 3.1)

Spec 3.1 asks for serializable multi-key transactions, ordered range scans and atomic
counters. The trait is exactly that: an ordered key-value store partitioned into named
tables, plus counter tables. All protocol logic is written once against it, so a
PostgreSQL or FoundationDB backend is a new impl of ~10 methods (S-5.6).

### S-3.1 Types

```rust
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TableKind { Map, Counter }

/// Every table of S-4.4. `name()` is the SQL table name; `kind()` is fixed per table;
/// `id()` is a stable u8 (for FDB key prefixes), assigned in the order of S-4.4 starting at 1.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Table { Account, Identity, /* ... every table of S-4.4 ... */ }
impl Table { pub const ALL: &'static [Table]; pub const fn name(self) -> &'static str;
             pub const fn kind(self) -> TableKind; pub const fn id(self) -> u8; }

pub struct KeyRange<'a> { pub start: Bound<&'a [u8]>, pub end: Bound<&'a [u8]> }
impl<'a> KeyRange<'a> {
    pub fn prefix(p: &'a [u8], buf: &'a mut Vec<u8>) -> Self; // [p, successor(p))
    pub fn all() -> Self;
}
#[derive(Copy, Clone)] pub enum Dir { Asc, Desc }

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("transaction conflict")] Conflict,        // retryable (serialization failure, SQLITE_BUSY)
    #[error("aborted by caller")]    Aborted,         // closure asked to roll back (S-3.3)
    #[error("wrong table kind")]     WrongKind,
    #[error("backend: {0}")]         Backend(String), // not retryable
    #[error("corrupt value in {table}: {msg}")] Corrupt { table: &'static str, msg: String },
}

pub trait ReadTx {
    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    /// Ordered scan (byte-lexicographic on keys), at most `limit` (1..=10_000) rows.
    fn scan(&mut self, t: Table, r: KeyRange<'_>, limit: usize, dir: Dir)
        -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError>;
    /// Counter tables: 0 when absent.
    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64, StoreError>;
    fn scan_counters(&mut self, t: Table, r: KeyRange<'_>, limit: usize, dir: Dir)
        -> Result<Vec<(Vec<u8>, i64)>, StoreError>;
}
pub trait WriteTx: ReadTx {
    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
    fn delete(&mut self, t: Table, key: &[u8]) -> Result<(), StoreError>;     // no-op if absent
    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError>;
    /// Atomic ADD (spec 10.4 "atomic ADD"). Creates the row at 0 first. A row whose value
    /// becomes 0 is deleted by the backend in the same transaction.
    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<(), StoreError>;
}

pub trait MetaStore: Send + Sync + 'static {
    /// One serializable read-only transaction (a consistent snapshot).
    fn read(&self, f: &mut dyn FnMut(&mut dyn ReadTx) -> Result<(), StoreError>) -> Result<(), StoreError>;
    /// One serializable read-write transaction. Commits iff `f` returns Ok. MAY call `f`
    /// more than once (after rolling back) when the backend reports Conflict; returns
    /// Conflict to the caller only when its own retry budget is exhausted.
    fn write(&self, f: &mut dyn FnMut(&mut dyn WriteTx) -> Result<(), StoreError>) -> Result<(), StoreError>;
}
```

Value size: up to 40 MiB per value MUST be accepted (a KeyringAppend's entries are stored
individually, the largest single value is a ≤1 MiB batch or a large epoch entry). Backends
with smaller value limits (FDB 100 KB) split values internally (spec 10.6 "parts of at most
90 KB"); that is invisible at this trait.

### S-3.2 Table kinds

`get/scan/put/delete/delete_range` on Map tables; `counter/scan_counters/add/delete/
delete_range` on Counter tables; anything else is `WrongKind` (a bug, mapped to 500).

### S-3.3 Async helpers and error plumbing

```rust
pub async fn run_read<T: Send + 'static, E: From<StoreError> + Send + 'static>(
    store: Arc<dyn MetaStore>,
    f: impl FnMut(&mut dyn ReadTx) -> Result<T, E> + Send + 'static) -> Result<T, E>;
pub async fn run_write<T: Send + 'static, E: From<StoreError> + Send + 'static>(
    store: Arc<dyn MetaStore>,
    f: impl FnMut(&mut dyn WriteTx) -> Result<T, E> + Send + 'static) -> Result<T, E>;
```

Implementation: `spawn_blocking`; inside, an adapter closure calls `f`; on `Err(e)` it
stores `e` in an `Option<E>` slot and returns `Err(StoreError::Aborted)` so the backend rolls
back; afterwards the helper returns the slot's error. Domain errors (`ApiError`) therefore
always roll the transaction back. `run_write` additionally retries the whole call up to 8
times with 5·2^k ms jittered backoff when the store returns `Conflict`, then maps it to 503
(S-7.9). FoundationDB counter queues and subscription positions (S-11.4) can each
use up to 32 retries under a time limit. An unknown commit outcome is never retried.
"One transaction" in this document means one `run_write` call.

---

## S-4 Keyspace and values

Derived from spec 10.6 (hosted keyspace) plus the server-only state this design needs.
Departures from 10.6 are listed in S-17 (notably per-owner chunk and manifest state,
issue SI-11).

### S-4.1 Key codec (order-preserving)

A key is the concatenation of its components, in the order listed for its table:

| Component | Encoding |
| --- | --- |
| `id16`, `id32` | the raw 16 or 32 bytes |
| `u16`, `u32`, `u64` | big-endian, fixed width |
| `ms` | the `Ms` value as `u64` big-endian (values are ≥ 0) |
| `str` | UTF-8 bytes with every `0x00` replaced by `0x00 0xFF`, then a terminating `0x00` |

`KeyRange::prefix(p)` scans `[p, succ(p))` where `succ` strips trailing `0xFF` bytes and
increments the last byte (empty result = unbounded). Helper builder:

```rust
pub struct K(Vec<u8>);
impl K { pub fn new() -> K; pub fn id(self, b: &[u8]) -> K; pub fn u16(self, v: u16) -> K;
         pub fn u32(self, v: u32) -> K; pub fn u64(self, v: u64) -> K; pub fn ms(self, v: Ms) -> K;
         pub fn str(self, s: &str) -> K; pub fn into_vec(self) -> Vec<u8>; }
pub struct KeyReader<'a>; // inverse: .id::<N>(), .u32(), .u64(), .ms(), .str()
```

### S-4.2 Raw protocol bytes

Protocol structures (`ChainEntry`, `KeyringEntry`, `Batch`, `Acceptance`) are stored as
the exact canonical bytes received (API Conventions: "stores and returns protocol
structures byte for byte"). The server only accepts canonical encodings (S-18 `decode_*`
reject non-deterministic CBOR), so the bytes are also the re-encoding of the value.

### S-4.3 Internal values

Map values are CBOR (ciborium) of the row structs below with serde default field naming
(field name = map key); byte fields use `#[serde(with = "serde_bytes")]` (fixed arrays:
`serde_bytes::ByteArray<N>`). Unknown fields are ignored on read; new optional fields MUST
be `#[serde(default)]`. Values named `{}` are the empty CBOR map `0xa0`. Values marked
`raw` are bytes without CBOR wrapping.

### S-4.4 Tables

`S`=space_id (id16), `A`=account_id (id32), `D`=device_id (id16), `M`=manifest_id (id32),
`C`=chunk_id (id32), `O`=owner account_id (id32), `W`=writer account_id (id32),
`ns`=namespace (str), `subj`=member subject id (id32, S-18 assumption P-6).

Accounts and sessions

| # | Table | Kind | Key | Value |
| --- | --- | --- | --- | --- |
| 1 | `account` | Map | A | `AccountRow` |
| 2 | `identity` | Map | issuer:str, subject:str | `{account_id: A}` |
| 3 | `identity_reset` | Map | issuer:str, subject:str | `{effective_ms: Ms}` last reset that took effect |
| 4 | `chain` | Map | A, n:u32 | raw `ChainEntry` |
| 5 | `chain_state` | Map | A | `ChainStateRow` |
| 6 | `device_signin` | Map | A, D | `{last_id_token_ms: Ms}` |
| 7 | `email_index` | Map | email_lc:str, A | `{}` |
| 8 | `enrollment` | Map | enrollment_id:str | `EnrollmentRow` |
| 9 | `enrollment_by_account` | Map | A, enrollment_id:str | `{}` |
| 10 | `pending_session` | Map | session_id:str | `PendingSessionRow` |
| 11 | `session` | Map | token_hash:id32 | `SessionRow` |
| 12 | `session_by_device` | Map | A, D, token_hash:id32 | `{}` |

Spaces, keyrings, logs

| # | Table | Kind | Key | Value |
| --- | --- | --- | --- | --- |
| 13 | `space` | Map | S | `SpaceRow` |
| 14 | `space_head` | Map | S | `HeadRow` (spec 10.6 `(space,"head")`) |
| 15 | `keyring` | Map | S, n:u32 | `KeyringRow` (10.6 `(space,"keyring",n)`) |
| 16 | `keyring_state` | Map | S | raw proto `KeyringState` snapshot (S-8) |
| 17 | `log` | Map | S, seq:u64 | `LogRow` (10.6 `(space,"log",seq,part)`, unsplit) |
| 65 | `log_head` | Map | S, seq:u64 | `{head: [32]}` head after batch `seq`; survives truncation, deleted only at space purge (S-9.2 step 10, S-9.13); id 65, listed here for readability |
| 18 | `devseq` | Map | S, D | `{device_seq: u64}` (10.6 `(space,"devseq",device)`) |
| 19 | `devbatch` | Map | S, D, device_seq:u64 | `{seq: u64, head: [32], batch_hash: [32]}` (idempotent append, S-9.2) |
| 20 | `member` | Map | S, subj | `MemberRow` (materialized keyring state) |
| 21 | `account_space` | Map | A, S | `{}` spaces where A is a (person/machine) member |
| 22 | `space_child` | Map | parent S, child S | `{}` mounts |
| 23 | `space_by_owner` | Map | O, S | `{}` |
| 24 | `link_token` | Map | token_hash:id32 | `{space_id: S, link_id: subj}`; exactly one space per bearer (links are never inherited, S-9.3.2; a link add whose `bearer_hash` is already present → `invalid_request`, S-9.3.1) |
| 25 | `lease` | Map | S | `LeaseRow` |
| 26 | `position` | Map | S, D | `{account_id: A, seq: u64, at_ms: Ms}` truncation floor (spec 6.7) |
| 27 | `checkpoint` | Map | S, keyring_n:u32 | `CheckpointRow` |
| 28 | `objection` | Map | S, checkpoint_n:u32, seq:u64, A | `{}` |
| 29 | `version` | Map | S, node_tag:id32, seq:u64, op:u16 | `VersionRow` (10.6 `(space,"node",node_tag,seq)`) |
| 30 | `version_id` | Map | S, node_tag:id32, version_id:id32 | `{seq: u64, op: u16}` |
| 31 | `retention_cursor` | Map | S | `{after: bytes, pass_started_ms: Ms, seq: Option<u64>, policy: bytes, next_ms: Option<Ms>}` |
| 32 | `overquota_day` | Counter | S, day:u32 | bytes accepted under 11.4 allowance that UTC day |
| 33 | `invite` | Map | invite_id:id16 | `InviteRow` |
| 34 | `invite_by_space` | Map | S, invite_id:id16 | `{}` |
| 35 | `invite_by_email` | Map | email_lc:str, invite_id:id16 | `{}` |

Storage and accounting

| # | Table | Kind | Key | Value |
| --- | --- | --- | --- | --- |
| 36 | `blob` | Map | C | `{size: u64, owners: u32}` physical object |
| 37 | `owner_chunk` | Map | O, C | `OwnerChunkRow` (10.6 `(chunk,"loc")` + `(chunk,"del")`, per owner) |
| 38 | `chunk_owner` | Map | C, O | `{}` |
| 39 | `chunk_ref` | Counter | O, C | refcount (10.6 `(chunk,"ref")`, per owner) |
| 40 | `owner_chunk_staged` | Map | staged_ms:ms, O, C | `{}` index for staged expiry |
| 41 | `owner_chunk_del` | Map | del_ms:ms, O, C | `{}` index for GC |
| 42 | `space_chunk` | Map | S, C | `{}` chunk reachable from S (have-query scope) |
| 43 | `chunk_space` | Map | C, S | `{}` |
| 44 | `mstate` | Map | O, M | `MStateRow` (10.6 `(manifest,"state")`, per owner) |
| 45 | `mstate_pending` | Map | created_ms:ms, O, M | `{}` index while not live |
| 46 | `mroot` | Counter | O, M | number of spaces S with `space_manifest(S,M) > 0` |
| 47 | `medge` | Map | O, M, index:u32 | raw 32-byte chunk id (10.6 `(manifest,"edge",chunk)`, ordered) |
| 48 | `medge_set` | Counter | O, M, C | occurrences of C in M's edge list |
| 64 | `medge_rev` | Counter | O, C, M | same count, reversed (upward search, S-9.4.7); id 64, listed here for readability |
| 49 | `space_manifest` | Counter | S, M | retained references in S (10.6 `(space,"manifest",id)`) |
| 50 | `manifest_space` | Map | O, M, S | `{}` spaces where M is referenced or was registered |
| 51 | `manifest_drop` | Map | O, M | `{enqueued_ms: Ms, next_index: u32}` GC work queue |
| 52 | `blob_delete` | Map | C | `{expired?}` file installs in progress and physical deletes pending. `expired` is present only after a recovery deadline passes |
| 53 | `reservation` | Map | reservation_id:str | `ReservationRow` |
| 54 | `reservation_expiry` | Map | expires_ms:ms, reservation_id:str | `{}` |
| 55 | `ns_used` | Counter | O, ns:str | bytes used by O in namespace (chunks + log + keyring) |
| 56 | `ns_reserved` | Counter | O, ns:str | outstanding reserved bytes |
| 57 | `acct_reserved` | Counter | O | outstanding reserved bytes (all namespaces) |
| 58 | `writer_used` | Counter | S, W | 10.6 `(account,"writer",space)` (all writers incl. owner) |
| 59 | `writer_reserved` | Counter | S, W | outstanding reserved bytes |

Namespaces and misc

| # | Table | Kind | Key | Value |
| --- | --- | --- | --- | --- |
| 60 | `ns_manifest` | Map | ns:str | `NsRow` |
| 61 | `ns_spaces` | Counter | ns:str | active spaces in the namespace |
| 62 | `idem` | Map | scope:str, key:str | `IdemRow` |
| 63 | `idem_expiry` | Map | at_ms:ms, scope:str, key:str | `{}` |
| 66 | `host` | Map | application key | Host identity, grants and application records |
| 67 | `object_reap` | Map | after_ms:ms, physical generation:id32 | `{pending: bool, attempts: u32}` for shared storage |
| 68 | `transient` | Map | coordination key | Disposable records, e.g. sign-in challenges and operator sessions |
| 69 | `due` | Map | queue, deadline and row or scheduling key | Deadline hints, queue slots and sweep cursors (S-12.1) |
| 70 | `reservation_by_space` | Map | S, reservation_id:str | `{}` |
| 71 | `link_token_by_space` | Map | S, token_hash:id32 | `{}` |

### S-4.5 Row structs

```rust
struct AccountRow { kind: AccountKind /* "person"|"machine" */, owner: Option<[u8;32]>,
    issuer: String, subject: String,            // "" for machine
    email: String, email_verified: bool,        // from the newest verified ID token
    plan: String, created_ms: Ms,
    status: AccountStatus /* "active"|"reset" */,
    reset_requested_ms: Option<Ms>, reset_effective_ms: Option<Ms>,
    prior_reset_ms: Option<Ms>,                 // identity_reset at creation time (InviteAdmin)
    master_blob: Vec<u8>, master_blob_updated_ms: Ms,
    #[serde(default)] quota_override: Option<u64> }   // tests only (S-16)
struct ChainStateRow { len: u32, head: [u8;32], state: Vec<u8> /* AccountState snapshot */ }
struct EnrollmentRow { account_id: [u8;32], device_id: [u8;16], dkem_public: Vec<u8>,
    dsig_public: Vec<u8>, client_id: String, namespace: String, requested_key: String,
    device_label: Option<String>, code: String, status: String /* pending|approved|declined */,
    created_ms: Ms, expires_ms: Ms }
struct PendingSessionRow { account_id: [u8;32], device_id: [u8;16], client_nonce: [u8;32],
    server_nonce: [u8;32], kem_ciphertext: Vec<u8>, shared_secret: [u8;32], created_ms: Ms,
    email: Option<String> /* verified email of the ID token, if one was presented */ }
struct SessionRow { session_id: String, account_id: [u8;32], device_id: [u8;16],
    session_key: [u8;32], created_ms: Ms, expires_ms: Ms, email: Option<String> }
struct SpaceRow { namespace: String, owner: [u8;32], parent: Option<[u8;16]>, region: String,
    status: String /* active|deleted */, created_ms: Ms, deleted_ms: Option<Ms>, min_suite: u8 }
struct HeadRow { seq: u64, head: [u8;32], oldest_seq: u64, keyring_len: u32,
    keyring_hash: [u8;32], epoch: u32 }
struct KeyringRow { hash: [u8;32], committed_ms: Ms, account_id: [u8;32], entry: Vec<u8> }
struct LogRow { head: [u8;32], committed_ms: Ms, account_id: [u8;32], device_id: [u8;16], batch: Vec<u8> }
struct MemberRow { kind: String /* person|machine|link */, role: String /* reader|writer|admin|owner */,
    checkpointer: bool, key_id: Option<[u8;32]> /* None for links */, inherited: bool,
    expiry_ms: Option<Ms>, writer_limit: Option<u64>, added_n: u32 }
struct LeaseRow { lease_id: String, account_id: [u8;32], device_id: [u8;16], expires_ms: Ms }
struct CheckpointRow { seq: u64, head: [u8;32], manifest_id: [u8;32], state_hash: [u8;32],
    signed_ms: Ms, released: bool }
struct VersionRow { kind: String /* version|tombstone|moved */, version_id: [u8;32],
    parents: Vec<[u8;32]>, manifest_id: Option<[u8;32]>, committed_ms: Ms, superseded: bool,
    author: Option<[u8;32]> /* signing account; absent in rows of older servers */ }
struct InviteRow { space_id: [u8;16], email: String, email_lc: String, role: String,
    with_history: bool, expires_ms: Ms, self_delivered: bool /* has verification key */,
    status: String /* pending|accepted|completed|cancelled */, inviter: [u8;32], keyring_n: u32,
    acceptance: Option<AcceptanceRec>, sent_count: u32, last_sent_ms: Option<Ms> }
struct AcceptanceRec { raw: Vec<u8>, account_id: [u8;32], account_key_id: [u8;32], accepted_ms: Ms }
struct OwnerChunkRow { size: u64, space_id: [u8;16], namespace: String, writer: [u8;32],
    staged_ms: Ms, del_ms: Option<Ms> }            // counted against quota iff del_ms is None
struct MStateRow { edges_hash: [u8;32], received: u32, complete: bool, live: bool,
    space_id: [u8;16] /* registered through */, created_ms: Ms }
struct ReservationRow { space_id: [u8;16], owner: [u8;32], namespace: String, writer: [u8;32],
    bytes: u64, consumed: u64, expires_ms: Ms }
struct NsRow { fetched_ms: Option<Ms>, attempt_ms: Ms, manifest_json: Option<String>,
    verified: bool, grant_sig_ok: bool }
struct IdemRow { req_hash: [u8;32], status: u16, content_type: String, body: Vec<u8>, at_ms: Ms }
```

---

## S-5 SQLite implementation (`SqliteStore`)

### S-5.1 Choice

`rusqlite 0.44` with `bundled` (SQLite 3.55.0), not `sqlx`: the trait is synchronous and
runs on blocking threads, we need `BEGIN IMMEDIATE` and precise transaction control, and
`bundled` removes the system-library dependency. No ORM, no migrations framework.

### S-5.2 Files and pragmas

File `<data_dir>/meta.sqlite3`. On every connection open, in this order:

```sql
PRAGMA journal_mode = WAL;       -- (persistent; checked = 'wal')
PRAGMA synchronous = FULL;       -- an ACKed batch must survive power loss (else clients
                                 -- that persisted (seq,head) would see a rollback, spec 6.5)
PRAGMA busy_timeout = 10000;
PRAGMA foreign_keys = OFF;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -65536;      -- 64 MiB
PRAGMA wal_autocheckpoint = 1000;
```

### S-5.3 Schema

Schema version 1, recorded in `CREATE TABLE IF NOT EXISTS _schema (version INTEGER NOT NULL)`
(one row). For every `Table` in `Table::ALL`:

```sql
-- Map tables
CREATE TABLE IF NOT EXISTS "<name>" (k BLOB PRIMARY KEY NOT NULL, v BLOB NOT NULL) STRICT, WITHOUT ROWID;
-- Counter tables
CREATE TABLE IF NOT EXISTS "<name>" (k BLOB PRIMARY KEY NOT NULL, n INTEGER NOT NULL) STRICT, WITHOUT ROWID;
```

SQLite compares BLOBs with `memcmp` then length, i.e. byte-lexicographic, which is the
order S-4.1 relies on. Opening a database whose `_schema.version` is greater than the
binary's is a `StartError`.

### S-5.4 Connections and transactions

- **Writer:** one `rusqlite::Connection` in a `std::sync::Mutex`. `write()` locks it, runs
  `BEGIN IMMEDIATE`, calls `f`, then `COMMIT` (or `ROLLBACK` on `Err`). A single writer
  makes every write transaction serializable. `SQLITE_BUSY`/`SQLITE_LOCKED` map to
  `Conflict`.
- **Group commit.** Asynchronous writers waiting for this connection can share a
  durable commit. The first caller collects up to 32 queued closures without a
  timer. Each runs in order with its own savepoint and statement error state.
  A rejected closure rolls back to its savepoint. A failed savepoint operation or
  outer commit invalidates the entire group. No caller sees a result before the
  group finishes, and other connections see only committed data. The direct
  `write()` method still runs one closure per transaction.
- **Readers:** a pool of 4 connections (`Mutex<Vec<Connection>>` + `std::sync::Condvar`).
  `read()` runs `BEGIN` (deferred), the closure, `COMMIT`: one WAL snapshot, so reads are
  serializable with respect to committed writes.
- Statements via `prepare_cached`. SQL per operation:
  - get: `SELECT v FROM t WHERE k = ?1`
  - scan asc: `SELECT k, v FROM t WHERE k >= ?1 AND k < ?2 ORDER BY k ASC LIMIT ?3`
    (Excluded/Unbounded bounds select the `>`/no-clause variants; desc uses `ORDER BY k DESC`)
  - put: `INSERT INTO t(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v`
  - delete: `DELETE FROM t WHERE k = ?1`; delete_range analogous to scan
  - add: `INSERT INTO t(k, n) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET n = n + excluded.n`
    then `DELETE FROM t WHERE k = ?1 AND n = 0`
- `SqliteStore::open(path) -> Result<Self, StoreError>`; tests use a file in a `tempdir`,
  never `:memory:` (multiple connections must share it).

### S-5.5 "One transaction" rules mapping

| Spec rule | Transaction |
| --- | --- |
| 6.4 commit (all 5 steps) | one `run_write` in S-9.2 |
| 7.3 removal + epoch; 7.4 step 5 inherited changes; 7.5 promotion; 7.7 | one `run_write` for a whole `KeyringAppend` incl. its batches (S-9.3) |
| 7.5 conditional commit | `expect` heads checked inside that same transaction |
| 10.4 step 1 edge slice | one `run_write` per slice (≤ 5,000 edges) |
| 10.4 step 3 make live + increment | inside the batch commit transaction |
| 11.2 step 2 reservation | one `run_write` |
| 11.2 step 5 staging ack | one `run_write` per chunk |
| 8.5/10.4 version removal → edge removal | removal + enqueue in one txn; edge deletion in ≤5,000-edge txns (S-12.2) |

### S-5.6 Notes for later backends (informative)

PostgreSQL: same two-column tables (`BYTEA`, `BIGINT`), `SERIALIZABLE`, retry on SQLSTATE
40001 → `Conflict`. FoundationDB: key = `table.id()` byte ‖ key, counters via the
little-endian `ADD` mutation, values > 90 KB split into parts; domain code already bounds
per-transaction work except `KeyringAppend`, which may exceed 10 MB for very large
revocations (hosted-profile concern, not M1).

---

## S-6 BlobStore (spec 3.1)

### S-6.1 Trait

```rust
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlobKey(pub [u8; 32]);          // M1: the chunk_id (no packs)
#[derive(Debug, thiserror::Error)]
pub enum BlobError { #[error("not found")] NotFound, #[error("range out of bounds")] Range,
                     #[error("io: {0}")] Io(#[from] std::io::Error) }
pub trait BlobStore: Send + Sync + 'static {
    /// Store immutable bytes. Idempotent: if the key exists with the same length, Ok.
    fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>>;
    /// Bytes [offset, offset+len). Range beyond the object is BlobError::Range.
    fn get_range(&self, key: BlobKey, offset: u64, len: u64) -> BoxFut<'_, Result<Bytes, BlobError>>;
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>>;
    /// Idempotent: deleting a missing key is Ok.
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>>;
}
```

### S-6.2 Local files (`FsBlobStore`)

- Root `<data_dir>/blobs`. Path of key `k`: `<root>/<hex[0..2]>/<hex[2..4]>/<hex>` with
  `hex = lowercase hex(k)`.
- `put` writes to `<root>/.tmp/<B64 16 random>` with `tokio::fs` and calls `sync_all`.
  At the same time, prepare the two parent directories and flush new directory
  entries on Unix. For HTTP uploads, the `blob_delete` journal commit can proceed
  in parallel too. Wait for all three operations to succeed before `rename`, then
  `sync_all` the final parent on Unix. A failed attempt may leave empty directories.
  If the final file already has the same length, discard the temporary file.
  A different length returns `Io` (corruption, logged).
- `get_range` opens the file, seeks and reads exactly the requested bytes.
  `delete` removes the file and flushes its parent directory on Unix, even
  when retrying a removal of a file that is already absent.
- On startup, delete everything in `<root>/.tmp`.

Upload staging files (S-10.6.3) live in `<data_dir>/tmp`, owned by the HTTP layer, not here.

---

## S-7 HTTP conventions

### S-7.1 Auth levels and principals

```rust
pub enum Principal {
    Public { ip: IpAddr },
    IdToken { ip: IpAddr, identity: VerifiedIdentity },
    Session { ip: IpAddr, session: SessionCtx },
    Link { ip: IpAddr, space_id: [u8;16], link_id: [u8;32] },
}
pub struct VerifiedIdentity { pub issuer: String, pub subject: String,
    pub email: Option<String> /* only if email_verified == true */, pub exp_ms: Ms }
pub struct SessionCtx { pub session_id: String, pub token_hash: [u8;32], pub account_id: [u8;32],
    pub device_id: [u8;16], pub kind: AccountKind, pub email: Option<String>, pub expires_ms: Ms }
```

| Level (API Conventions) | Accepted | Check |
| --- | --- | --- |
| Public | anything | none (rate limit by IP) |
| ID token | `id_token` JSON member, or `FSync-Id-Token` header when the body is CBOR or absent | S-13.3 |
| Session | `Authorization: FSync <token>` + `FSync-Timestamp` + `FSync-MAC` | S-7.3 |
| Session, with a role | Session, then the space or account check of the call | S-9.1 |
| Link | `Authorization: FSync-Link <bearer B64>` | S-7.4 |

Extraction failures are `unauthorized` (401). A call that accepts "Session or Link"
dispatches on the `Authorization` scheme (`FSync` vs `FSync-Link`, case-sensitive,
single space).

### S-7.2 Bodies, media types and limits

| Body kind | Request `Content-Type` | Response |
| --- | --- | --- |
| JSON | `application/json` | `application/json` |
| one CBOR structure | `application/cbor` | — |
| CBOR sequence | `application/cbor-seq` | `application/cbor-seq` |

A wrong or missing request content type is `invalid_request`. JSON request parsing ignores
unknown members (API: additions are ignorable); Hex/B64/Time members are validated per S-2.2.
Body limits (exceeding → the code in the column, checked from `Content-Length` before
reading and while streaming):

| Route | Max body | Code |
| --- | --- | --- |
| `POST /v1/spaces/{id}/log` | `max_batch_bytes` = 1,048,576 | `batch_too_large` (413) |
| `POST /v1/keyring` | 33,554,432 = `max_keyring_append_bytes` (the normative encoded-`KeyringAppend` limit, S-9.3) | `invalid_request` |
| `POST /v1/spaces` | 8,388,608 | `invalid_request` |
| `POST /v1/accounts/{id}/chain`, `POST /v1/invites/{id}/accept` | 1,048,576 | `invalid_request` |
| `PUT /v1/spaces/{id}/chunks` | streaming, S-10.6.3 | — |
| all JSON bodies | 1,048,576 | `invalid_request` |

A buffered body must arrive within `uploads.idle_timeout_secs` plus one second per started
16 KiB of its declared (else maximum) size, or the call fails with `unavailable`.
Capacity shared with other callers is never held for an unauthenticated body, with one
bounded exception: a `POST /v1/spaces/{id}/commit` whose session is only checked in its
transaction can use half of the commit slots. Beyond that the session is looked up first,
and one account gets at most 64 of the remaining slots.

Each server handles up to eight shared-object media reads at once, separate from
ordinary chunk streams. A `POST /v1/references/fetch` that waits five seconds
for a slot gets `unavailable`. The SDK retries that read up to twice with
backoff. It honors `Retry-After` and returns the error to the caller for waits
over one minute. Each attempt checks access to the requested version again.

### S-7.3 Request MAC (Session level)

Headers: `Authorization: FSync <session_token>`, `FSync-Timestamp: <unix seconds,
decimal ASCII, no sign>`, `FSync-MAC: <B64 of 32 bytes>`.

MAC input: crypto.md C-17.3 is normative byte for byte:
`m = u16_be(len(method)) || method || u32_be(len(target)) || target || body_hash(32) ||
u64_be(timestamp)`, `MAC(K_sess, "fsync request v1", m)`, with `body_hash =
BLAKE3(body)` (of `b""` when there is no body), `method` and `target` (path plus `?query`)
exactly as sent. The server calls only `fsync_crypto::session::SessionKey::
verify_request_mac` (proto's `auth::*` merely forwards to it, S-18 P-9); it never builds
the bytes itself. Output 32 B, B64 in the header.

Server steps, in order (all failures `unauthorized`):
1. Parse headers; MAC decodes to exactly 32 B.
2. `|clock.now_ms()/1000 - timestamp| <= 60`.
3. Load `session[blake3(token)]`; exists and `expires_ms > now`.
4. Buffer the body (route limit S-7.2), compute the MAC, compare in constant time
   (`blake3::Hash` equality).
5. Account `status == active`; the device is current in the account's chain (S-8; cached
   per `(account, chain len)`); for machine accounts, registered and not revoked in the
   owner's chain (spec 14.2).

The path is the one the server receives; deployments behind a path-rewriting proxy are
unsupported. No replay cache (TLS assumed; all mutating calls are idempotent by content or
by key, S-7.10).

### S-7.3.1 `Date` response header

Every HTTP response carries `Date` (IMF-fixdate, RFC 9110) computed from
`Clock::now_ms()`, set by a response middleware on all routes (including errors and
`/oidc`). hyper adds its own system-time `Date` only when the header is absent, so the
middleware value wins. Clients correct skew from this header (client.md C-7.2); with the
test `OffsetClock` (S-2.1) it therefore agrees with the S-7.3 timestamp check.

### S-7.4 Link principal (spec 7.6, API Sessions notes)

`bearer` = B64 decode to 32 B; `token_hash = crypto::bearer_hash(bearer)` (S-18 C-8);
look up `link_token`; the space must be active and the link member must still exist.
Links may call only: `GET /v1/spaces/{id}`, `/keyring`, `/log`, `/checkpoints`,
`POST /v1/spaces/{id}/chunks/read`, for their own space (another space → `not_found`),
and `GET /v1/accounts/{id}/chain` (SI-47).
Links never append (SI-8). A link reads exactly one space: link members are never inherited
into mounted descendants (S-9.3.2), so a link client does not follow mounts in M1
(client.md C-14.6) and `link_token` maps each bearer to one space.

### S-7.5 Session establishment

See S-10.2 (calls) and S-9.11 (algorithm).

### S-7.6 Pagination

`after` (opaque string), `limit` (integer 1..=1000, default 100; out of range →
`invalid_request`). The server fetches `limit + 1` rows; if more remain, `next` is the
cursor of the last returned item. Cursor = lowercase hex of that item's key suffix in the
list's index (e.g. `space_id` for `GET /v1/spaces`, `invite_id` for invite lists,
`enrollment_id` string as-is). Items are ordered by that key ascending.

### S-7.7 Times and numbers in JSON

`Bytes` and counters are JSON integers (≤ 2^53). `Time` per S-2.2.

### S-7.8 CORS

`CorsLayer`: any origin; methods GET, POST, PUT, DELETE, OPTIONS; allowed headers
`authorization, content-type, fsync-timestamp, fsync-mac, fsync-id-token,
idempotency-key`; exposed `retry-after, date`; max-age 600. Required for wasm clients
(`date` is not CORS-safelisted; browser clients read it for skew correction, S-7.3.1,
client.md C-7.2).

### S-7.9 Errors (API Errors page)

`ApiError { code: ErrorCode, detail: Option<String>, extras: ProblemExtras }` rendered as
`application/problem+json`:

```json
{ "type": "urn:fsync:error:<code>", "title": "<title>", "status": <http>,
  "code": "<code>", "detail": "...", <extras> }
```

Extras: `retry_after` (lease_held, rate_limited; also the `Retry-After` header, integer
seconds, ceil), `keyring_n` (stale_keyring: current keyring **length**, SI-5), `seq`
(head_conflict: current log seq; bad_device_seq: the device's last committed
`device_seq`), `oldest_seq` (seq_truncated), `region`/`api` (wrong_region; never emitted
in single-node), `account_id` (the `invalid_request` of `POST /v1/accounts` for a bound
identity, SI-47), `space_id` (`REJECT` of a subscribe that fails for one space, S-11.3).
These are proto's `Problem` fields (`Problem.account_id: Option<AccountId>`,
`Problem.space_id: Option<SpaceId>`; codes `ErrorCode::{Internal, Unavailable}` for the
last two rows below; S-18 P-11). Over WebSocket the same members go in `REJECT` (S-11.3).

Status and title per code (titles are fixed strings):

| code | HTTP | title |
| --- | --- | --- |
| invalid_request | 400 | Invalid request |
| unauthorized | 401 | Unauthorized |
| signin_required | 401 | Sign-in required |
| not_member | 403 | Not a member |
| key_not_held | 403 | Account key not held |
| not_writer | 403 | Not a writer |
| not_admin | 403 | Not an admin |
| invite_email_mismatch | 403 | Invitation email mismatch |
| quota_exceeded | 403 | Quota exceeded |
| not_found | 404 | Not found |
| stale_keyring | 409 | Keyring has advanced |
| bad_device_seq | 409 | Device sequence mismatch |
| head_conflict | 409 | Log head has moved |
| chain_conflict | 409 | Account chain has advanced |
| lease_held | 409 | Write lease held |
| invite_used | 409 | Invitation already used |
| invite_expired | 410 | Invitation expired |
| seq_truncated | 410 | Log position truncated |
| batch_too_large | 413 | Batch too large |
| reservation_exceeded | 413 | Reservation exceeded |
| wrong_region | 421 | Wrong region |
| bad_chunk_id | 422 | Chunk ID mismatch |
| missing_chunk | 422 | Missing chunk |
| suite_rejected | 422 | Suite rejected |
| rate_limited | 429 | Rate limited |
| internal | 500 | Internal error (SI-38) |
| unavailable | 503 | Temporarily unavailable (SI-38) |

Unknown routes and wrong methods → `not_found`. Store `Backend`/`Corrupt`, blob I/O and
panics → `internal` (detail omitted; logged). Exhausted `Conflict` → `unavailable` with
`Retry-After: 1`.

### S-7.10 Idempotency (API Conventions)

- Applies to any `POST` or `DELETE` that carries `Idempotency-Key` (1..=255 visible ASCII
  chars; otherwise `invalid_request`), except the calls that are idempotent by content
  (`.../log`, `.../chunks`, `.../edges`, `.../chunks/have`, `.../chunks/read`) and
  `/v1/sessions*`, where the header is ignored.
- Scope string: `a:<account hex>` (Session), `i:<issuer>|<subject>` (ID token),
  `l:<token_hash hex>` (Link), `p:<ip>` (Public).
- `req_hash = BLAKE3(method || 0x00 || path_and_query || 0x00 || body)`.
- Before running: if `idem[scope,key]` exists and `at_ms + DAY > now`: same `req_hash` →
  replay stored status, content type and body verbatim; different → `invalid_request`
  ("Idempotency-Key reused"). A transaction claims an unused key by writing
  status zero and a random 16-byte claim ID in the body. Duplicate requests wait
  up to five seconds for a reply. A claim can be replaced after 30 seconds. A claimed
  request runs to its end even if its client disconnects, so that the client's retry finds
  a reply or a released claim.
- A session or link credential is authenticated and charged (S-7.12) before the body is
  buffered. A replay therefore counts against the rate limits like any other call.
- The transaction changing the resource verifies claim ownership and replaces
  the claim with its reply. The middleware finishes an outstanding claim for
  other responses. Never return the pending body. Release claims for 429 or
  server errors. S-12.1 sweeps expired claims and replies via `idem_expiry`.
- Idempotency by content: batches (S-9.2 step 3), keyring appends (S-9.3 step 2), chain
  entries (S-10.3.4), chunks (S-10.6.3), edges (S-9.4.2).

### S-7.11 Discovery path

Serve the instance document at `/.well-known/fsync.json` and, as an alias with the
same body, `/.well-known/fsync` (SI-2).

### S-7.12 Rate limits

In-memory token buckets (`ratelimit.rs`), keyed by principal (account for Session; token
hash for Link; IP otherwise; IP from the socket, or the first `X-Forwarded-For` entry when
`rate_limit.trust_forwarded_for`). Defaults (config S-15):

| Bucket | Rate | Burst |
| --- | --- | --- |
| per account (all Session calls + realtime requests) | 50/s | 200 |
| per IP (Public, ID token, Link) | 10/s | 50 |
| `POST /v1/recovery/master-blob` per account | 10/hour | 10 |
| `POST /v1/me/reset` per account | 5/day | 5 |
| `POST /v1/enrollments` per identity | 10/hour | 10 |
| invite send per invite | 1/60 s and 5/day | — |
| realtime `LIVE` per connection per space | 50/s | 100 (excess dropped silently) |

Exceeded → `rate_limited` with `retry_after = ceil(seconds until one token)`. Disabled
entirely when `rate_limit.enabled = false` (tests).

---

## S-8 Protocol state the server keeps

The server never interprets content, but it MUST track two verification state machines
from `fsync-proto`, the same ones the client uses: `chain::AccountState` and
`keyring::KeyringState` of encoding.md E-21 (incremental, cloneable, snapshot-encodable;
S-18 P-2, P-3). The server writes no who-may-sign or L1/L2 logic of its own; it only adds
the server-only rules of S-9.2.1 and S-9.3.1 that need server tables (logs, manifests,
accounts by id).

- **Account chain** (`AccountState`): devices (current or removed, `DKem`/`DSig` public
  keys), account keys (id, generation, holders, primary flag), master public key, machine
  registrations (registered/revoked). Snapshot (E-21 snapshot encoding) in
  `chain_state.state`; cache `(account, len) → Arc<AccountState>` in an LRU (1,024 entries).
- **Keyring** (`KeyringState`): owner, namespace, min suite, parent, epoch, members (role,
  checkpointer, key id, key gen, first epoch, inherited, expiry, writer limit, kind),
  invites, mount key, the hash of the newest entry and the length. Snapshot in
  `keyring_state`; LRU keyed by `(space, len)`.

Both are re-read inside each write transaction (the snapshot row is the source of truth;
the cache is keyed by length+hash so a stale cache entry is never used).

Materialized rows (`member`, `account_space`, `space_child`, `link_token`, `invite*`,
`checkpoint`, `space_head.epoch`) are updated in the same transaction as the keyring
entry that changes them; they exist for listing and indexes only.

**Authorization helper** (used by every space-scoped call):

```rust
fn authorize_space(tx, p: &Principal, space: [u8;16], need: Need) -> Result<SpaceAuth, ApiError>
enum Need { Read, Member, Write, Admin, Owner }
```

1. `space` row missing or `status = deleted` → `not_found`.
2. Link principal: must be this space's link member; `Need::Read` only (else `not_found`).
3. Session: `member[space, account]` missing → `not_member`. Machine member with
   `expiry_ms <= now` → `not_member` (spec 7.9 "MUST reject the machine account's batches
   and reads after it").
4. The session device MUST hold the membership's `key_id` at its current generation in
   the account chain or the server returns `key_not_held` (spec 14.2). For `Read`
   alone a primary holder may read a person's recoverable app spaces as a reader,
   even when the account owns the space. This exception does not permit checkpoints,
   sending live updates or acting as a `Member` to change a keyring.
5. `Need::Write`: role ∈ {writer, admin, owner} else `not_writer`. `Need::Admin`: role ∈
   {admin, owner} else `not_admin`. `Need::Owner`: account = owner else `not_admin`.

---

## S-9 Domain algorithms

### S-9.1 Effective roles

Role of an account in a space = `owner` if it is the genesis owner, else its `member`
row's role. Checkpointer = role ∈ {admin, owner} or the member's `checkpointer` flag
(spec 7.2). "Primary-key holder" = the session device holds the account's primary key
at its current generation (`AccountState::is_primary_holder`).

### S-9.2 Batch commit (spec 6.4, 10.4 step 3, 11.4, 7.9, 6.7)

`commit_batch(tx, ctx, batch_bytes, expected_keyring_len: Option<u32>) -> Result<Ack>` is
shared by `POST /v1/spaces/{id}/log`, realtime `APPEND` and the batches of a
`KeyringAppend`. Caller holds the space's sequencer. Steps, in order, all in one
transaction; the first failing step's code is returned:

1. `len(batch_bytes) <= 1,048,576` else `batch_too_large`.
2. `Batch::decode_canonical` (S-18 P-1) else `invalid_request`. `batch.space_id` equals
   the target space (path or KeyringAppend entry) else `invalid_request`. The full
   structural checklist (S-9.2.1 B1-B6) runs at step 6.
3. `batch.account_id == session.account_id` else `unauthorized`. (A device uploads its
   own account's batches; this keeps quota, lease and machine-expiry attribution exact.)
   **Idempotent replay (before any commit rule, SI-16):** if
   `devbatch[space, batch.device_id, batch.device_seq]` exists with `batch_hash ==
   BLAKE3(batch_bytes)`, return its stored `{seq, head}` with no state change and no
   event (a resend after a lost ACK must not meet `stale_keyring` or `bad_device_seq`).
4. `authorize_space(.., Need::Write)` for the session (S-8): `not_found`, `not_member`,
   `key_not_held`, `not_writer`.
5. Lease: `lease[space]` with `expires_ms > now` held by a different device →
   `lease_held` with `retry_after = ceil((expires_ms - now)/1000)`. The holder device's own
   batches pass (same rule as S-9.3 step 4).
6. Device current in the account chain **now** (spec 6.4 step 1; `AccountState` query,
   P-2) else `unauthorized`; then `log::verify_batch_static(batch_bytes, &space,
   keyring.min_suite(), key)` (encoding.md E-21.3, P-4), where `key(account, device,
   keyring_len)` returns the device's signing key if `account == session.account_id` and
   the device is current in that account's chain now (else `BatchError::Signer`):
   canonical decoding, Merkle `root` recomputed, every L1 rule of S-9.2.1 including the
   suite rules (B6, against the genesis `min_suite`), and the composite signature over the
   batch signing input. Then `KeyringState::check_batch_author(&batch)` (role at prefix
   `keyring_len`). Errors: `BadSignature`/`Signer` → `unauthorized`; `Suite` →
   `suite_rejected`; `NotWriter` → `not_writer`; `KeyringAhead` and any other S-9.2.1
   failure → `invalid_request` (step 8 then pins `keyring_len` exactly).
7. Every op's `epoch` equals the keyring's current epoch (after any entries of the same
   KeyringAppend) else `invalid_request` (spec 4.4 "New writes MUST use the newest epoch").
   This is the newest epoch at prefix `keyring_len` once step 8 passes; a client that is
   served a batch with `op.epoch != e*` classifies it as tampering
   (`TamperCheck::EpochAtKeyring`, client.md C-9.2), never `FaultyOp`.
8. `batch.keyring_len == expected` where `expected` = current keyring length (for a
   KeyringAppend: the length after the request's entries for that space, S-9.3) else
   `stale_keyring` with `keyring_n = expected` (spec 6.4 step 2).
9. `device_seq`: `last = devseq[space, device].device_seq` (0 if absent).
   - `batch.device_seq == last + 1` → continue.
   - otherwise `bad_device_seq` with `seq = last` (spec 6.4 step 3).
10. `batch.seen_seq <= head.seq` else `invalid_request`. If `seen_seq = 0`,
    `seen_head = HEAD_0`; else `seen_head` equals `log_head[space, seen_seq].head` (table 65,
    which survives truncation, so the check is unconditional). Mismatch → `invalid_request`
    (client.md C-9.2 step 6 `SeenHead` treats it as tampering for every `seen_seq`, including
    truncated ones a client verified from genesis; encoding.md E-18.4; SI-49).
11. Over-quota rule (S-9.5.4) else `quota_exceeded`.
12. For each op, `plain::server_view(op)` (encoding.md E-21, P-5; already validated in
    step 6). Then, in op order:
    - **Manifest references** (version ops with a manifest, and other kinds' manifest refs,
      S-9.4.6): `check_manifest_ref(owner, space, M, edges_hash, session.account)`:
      `mstate[owner, M]` exists and `complete`; if the op carries `edges_hash`, it equals
      `mstate.edges_hash` (spec 5.3 "server MUST check the edge list against edges_hash")
      else `invalid_request`; if `mstate` is absent or incomplete → `missing_chunk`
      (API: "an op references a manifest whose edges are not ready"). Additionally, either
      `manifest_space[owner, M, space]` exists, or some `manifest_space[owner, M, T]` names a
      space `T` of which the batch's account is a current member (spec 10.4 "member of both
      spaces") → else `missing_chunk`.
    - **Version records** (`version`, `tombstone`, `moved`): insert `version[space, node_tag,
      seq, op_index]` with `superseded = false`, `version_id[...]`; for each parent
      `version_id` found in `version_id[space, node_tag, parent]`, set that record's
      `superseded = true` (missing parents are ignored). Version ops with a manifest:
      `ref_manifest(space, M)` (S-9.4.4).
    - **`versions: none` policy** (spec 8.5): if the effective retention of the space
      (S-9.12.4) has `versions: none`: remove every record of this node that is now
      superseded; if all of the node's heads are tombstones, remove every record of the node
      (S-9.6.3 `remove_record`). Inside a `KeyringAppend` this pruning is deferred: the
      touched `(space, node_tag)` pairs are collected and pruned once after the request's
      last batch, in the same transaction (S-9.3 step 9), so a promotion's S′ batches can
      reference manifests whose parent records the parent's `moved` ops supersede,
      whatever the batch order (S-9.3.3).
    - **Objection** (`objection` op naming checkpoint keyring index `n`): if
      `checkpoint[space, n]` exists, insert `objection[space, n, seq, account]` and queue
      notification `checkpoint_objection` (S-11.5) to every member account.
13. `seq = head.seq + 1`; `new_head = proto::log_head(head.head, batch_bytes)` (spec 6.4
    step 4; `head_0` = 32 zero bytes, S-18 P-7).
14. Write `log[space, seq] = LogRow{head: new_head, committed_ms: now, ..}`,
    `log_head[space, seq] = {head: new_head}`, `devseq`, `devbatch[space, device, device_seq] = {seq, head: new_head, batch_hash:
    BLAKE3(batch_bytes)}`,
    `space_head{seq, head}`; usage `ns_used[owner, ns] += len`, `writer_used[space,
    account] += len` (log bytes count, spec 11.1, SI-20); if accepted under the 11.4
    allowance, `overquota_day[space, day] += len`.
15. Truncation floor: `position[space, device] = {seq: max(old, batch.seen_seq), at_ms: now}`.
16. Effect: publish `Batches{space, [(seq, new_head, batch_bytes)]}` (S-11.6). Return
    `{seq, head: new_head}` (spec 6.4 step 5).

#### S-9.2.1 Batch validity checklist

Every rule below is implemented once in proto's shared validators (encoding.md E-21
`log::verify_batch_static`, `plain::server_view`, `KeyringState` queries) and called by both
server and client; the server MUST NOT accept a batch that fails any of them, because a
client treats each failure in a served batch as tampering (encoding.md E-2.8; client.md
`NonCanonical`/`KeyringRule`, not `FaultyOp`). Code: `invalid_request` unless stated.

| # | Rule | Source |
| --- | --- | --- |
| B1 | Canonical FS-CBOR for `Batch`, every `OpEnvelope` and every embedded `plain`; no trailing bytes; `len(batch_bytes) <= 1 MiB` (`batch_too_large`) | E-2, E-7, E-10.1 |
| B2 | `ops` non-empty; `root` equals the recomputed Merkle root | E-10.1, E-10.2 |
| B3 | Each op: `version = 1`; `nonce` 24 B; `len(ct)` a positive multiple of 256; `plain` decodes as the kind's `Plain` (`h''` for meta/tree/doc); `node_tag` rules of E-8.1 | E-7, E-8.1, E-9.4 |
| B4 | `parents` sorted ascending and unique; non-empty for `tombstone` only (`MovedPlain.parents` may be empty, e.g. a folder moved by a promotion). Checked only by proto's `verify_batch_static` (E-2.9); the server adds no stricter parent rule | E-8.1, E-8.2 |
| B5 | `version_id` recomputed for `version`, `tombstone`, `moved` (content = `manifest_id` / `TOMBSTONE_MARKER` / `MOVED_MARKER`, envelope `node_tag`, sorted parents) | E-8.2 |
| B6 | Suites: `Batch.suite` and every `OpEnvelope.suite` supported and ≥ the genesis `min_suite` (else `suite_rejected`); `Batch.suite` equals the suite byte of `sig` (suite-equality rule, else `invalid_request`) | E-2.8, E-7, E-10.1, crypto.md C-4 |
| B7 | Every other rule marked L1 in encoding.md (E-2.8 "every rule marked (L1)"), as implemented by `verify_batch_static` | E-2.8 |

The L2 rules of a batch the server checks with its own tables are S-9.2 steps 3-10
(signer, device current, epoch, `keyring_len`, `device_seq`, `seen_seq`/`seen_head`) and
the manifest references of step 12.

### S-9.3 Keyring append (spec 7.3-7.7, API `POST /v1/keyring`)

`append_keyring(ctx, req: KeyringAppend) -> KeyringAppendResponse`.

**Request limits (normative, all three; any violation → `invalid_request`):**
- `len(cbor(KeyringAppend)) <= 33,554,432` bytes (`max_keyring_append_bytes`; the HTTP body
  limit of S-7.2 and the `KeyringAppend` body of realtime `KEYRING_APPEND`, S-11.1);
- 1..=4096 entries;
- 0..=256 batches (each batch also ≤ 1,048,576 bytes, S-9.2 step 1).

256 batches of 1 MiB do not fit in 32 MiB; the byte limit is the one that binds. Clients
compute `len(cbor(KeyringAppend))` before sending and fail locally with `Error::TxTooLarge`
when it exceeds 33,554,432 bytes or 256 batches (client.md C-8.5/C-14.2, prolly-tree.md
PT-8.7 step 2). Rewrap batches after a history break (client.md C-14.1) are ordinary log
appends (`POST /v1/spaces/{id}/log`) after the KeyringAppend commits, never inside it.

Before the transaction: collect every space named by an entry, a
batch or `expect`, plus every existing mounted descendant of each (via `space_child`,
transitively, depth ≤ 16) and the parents named by genesis entries; lock their sequencers
in ascending order. Inside the transaction the descendant set is recomputed; if it
contains a space that is not locked (a mount committed in between), abort, release, and
start over (at most 3 attempts, then `unavailable`). New mounts can only be created under
a locked parent, so the set is stable once locked. Then one transaction:

1. **Decode** with `KeyringAppend::decode_canonical` (P-1) → entries and batches with their
   canonical bytes. Any failure, or any request limit above violated → `invalid_request`.
2. **Replay check.** If every entry already exists byte-identical at `keyring[space, n]`
   and every batch is an idempotent replay (S-9.2 step 3), return the response built from
   the stored rows. If some but not all entries exist identically → `stale_keyring`.
3. **Space existence.** Each space named by a non-genesis entry, batch or `expect` must
   exist and be active (else `not_found`). A genesis entry (n = 0) must name a space that
   does not exist (else replay handled in 2, otherwise `invalid_request`).
4. **Lease.** For each named space with a live lease (`expires_ms > now`): held by another
   device → `lease_held` with `retry_after`; held by the session device → allowed (if
   `req.lease_id` is present it must equal the lease's id, else `invalid_request`). A
   `lease_id` naming no live lease of the caller is ignored (the lease may have expired;
   the conditional `expect` still protects the commit).
5. **Expect.** For each `(space, head)` in `expect`: the caller must pass
   `authorize_space(Read)` for that space; current `space_head.head` (before this request's
   batches) must equal it, else `head_conflict` with `seq` = current seq (spec 7.5 step 3,
   API).
6. **Entries, in array order.** Each entry is applied to its space's state as left by
   earlier entries of this request. For each entry:
   1. `entry.account_id == session.account_id` else `unauthorized`.
   2. `n` must equal the space's current length and `prev` the current head hash, else
      `stale_keyring` with `keyring_n` = current length (API: "an entry's prev is not the
      current keyring head").
   2b. **Log anchor:** `(entry.log_seq, entry.log_head)` must equal the space's current
      `(seq, head)` (before this request's batches; `(0, HEAD_0)` for a new space), else
      `head_conflict` with `seq` = current seq (SI-46, client.md C-23.5 item 1). This makes
      "keyring entries anchored before a batch" (spec 6.5 step 4) exactly the entries
      committed before it.
   3. `KeyringState::apply(entry_bytes, device_valid)` (encoding.md E-21, P-3), with the
      device-validity callback answering from the signer's current `AccountState`:
      signature by a current device of the signer account; who-may-sign (spec 7.3: admin
      as of n-1; `checkpoint` by a checkpointer; `account-key` by the member it concerns);
      every L1 rule and the server-checkable L2 rules of the S-9.3.1 checklist (K1-K9).
      Errors map: signer not allowed → `not_admin`; suite below minimum → `suite_rejected`;
      bad signature or non-current device → `unauthorized`; any other failure →
      `invalid_request`.
   4. Server-only rules per kind, S-9.3.1.
   5. Store `keyring[space, n] = {hash: keyring_entry_hash(bytes), committed_ms: now, ..}`,
      update `keyring_state`, `space_head.keyring_len/keyring_hash/epoch`, materialized
      rows; usage `ns_used[owner, ns] += len`, `writer_used[space, account] += len`.
7. **Membership propagation** (spec 7.4 step 5, 7.5 "cannot be removed there"), S-9.3.2.
8. **Removal epochs** (spec 7.3, 7.7; encoding.md E-6.4 L2; checklist K4): in each space
   T, a run of consecutive `member` removals (direct or inherited) is **immediately**
   followed, in T's entry sequence within this request, by exactly one `epoch` entry for
   T (n of the last removal + 1), and that epoch has a non-null `mount_public`; a removal
   that is the last entry of T in the request, or is followed by any other kind, →
   `invalid_request`. Recipient exactness (K5) already excludes the removed subjects.
   client.md C-8.2 builds runs of removals followed by one epoch, which satisfies this.
   **History-less adds** (K9, S-9.3.2) follow the same adjacency: a history-less
   `MemberAdd` in T (classified by `wraps = []` alone, K9), and each inherited copy of one
   in a descendant D, is immediately followed by one history-break `epoch` entry of that
   space with a non-null `mount_public`. A space whose `KeyringState::pending_epoch()` is
   still true after the request's last entry → `invalid_request`; per encoding.md E-21.2,
   `pending_epoch()` is true after a history-less add as after a removal run.
9. **Batches, in array order**: `commit_batch(.., expected_keyring_len = Some(len after
   this request's entries for that space))` (S-9.2; SI-6). Lease check per step 4. All
   entries of the request (step 6) are applied before the first batch, so a batch for a
   space created by this request (promotion S′, S-9.3.3) finds S′'s genesis, epoch 0 and
   checkpoint in place and its manifest references resolve through the parent
   (S-9.2 step 12, "member of both spaces"). Batch order between spaces is free; the
   deferred `versions: none` pruning (S-9.2 step 12) runs after the last batch.
10. **Response**: `spaces` = one item per space that received entries, in order of first
    appearance: `{space_id, keyring_n: len-1, keyring_hash}`; `batches` = one item per
    batch in request order.
11. **Effects** (in this order, per space in ascending space_id): `Keyring` event, then
    `Batches` event; notifications (`space_added` to accounts newly added as person/machine
    members of any space, including via genesis; `invite_received` for each new invite to
    every account in `email_index[email_lc]`); worker kick for namespace manifest fetch
    when a space was created.

#### S-9.3.1 Per-kind server rules

**Keyring entry checklist.** Implemented by proto's shared `KeyringState::apply`
(encoding.md E-21) and used identically by the client verifier; a client treats a served
entry that fails any of these as tampering (`NonCanonical`/`KeyringRule`). Code
`invalid_request` unless stated.

| # | Rule | Source |
| --- | --- | --- |
| K1 | Every encoding.md L1 rule: canonical FS-CBOR, `body` decodes as `kind`, `kind = genesis` iff `n = 0`, genesis zero `prev`/`space_id`/anchor, later `space_id` = derived id, `MemberRecord` L1 rules (including `inherited = true` ⇒ `first_epoch = 0`, E-6.2), list sorting/uniqueness of E-6.4 (`EpochBody.wraps` and `HistoryBridge.wraps` are `[* MemberWrap]`, possibly empty), every `ParentWrap` (in `EpochBody.parent_wrap` and `HistoryBridge.parent_wrap`) has `mount_key_id = ids::mount_key_id(mount_public)`, namespace syntax, exactly one owner in genesis | E-2.8, E-6.1-E-6.4, E-6.6 |
| K2 | Suite: `entry.suite` supported and ≥ genesis `min_suite` (else `suite_rejected`); `entry.suite` equals the suite byte of `sig` and of every public key, KEM ciphertext and wrap inside the body (`mount_public`, `LinkKeys`, `MemberWrap.wrapped`, `ParentWrap.wrapped`, `ParentWrap.mount_public`, `KeyWrap.wrapped`, `AccountKeyBody.public`, and the same fields inside `HistoryBridge.parent_wrap`) | E-2.8 suite-equality (L1), crypto.md C-4 |
| K3 | Signature by a current device of the signer account; who-may-sign of spec 7.3 (`not_admin` / `unauthorized`) | E-21, spec 7.3 |
| K4 | A run of `member` removals, and a history-less `MemberAdd` (K9) or an inherited copy of one (S-9.3.2), is immediately followed by one `epoch` entry of that space in the same request (S-9.3 step 8). Single-space mount rule, run by `apply`: **every epoch entry whose `history` is a `HistoryBridge`, and every epoch entry that ends a removal run, has a non-null `mount_public`** (this also covers a descendant's break epoch after an inherited history-less add, which `apply` on D alone cannot classify). The server adds only the cross-space presence/adjacency check of S-9.3.2 | E-6.4 (L2), E-2.9 items 2, 5 |
| K5 | `EpochBody.wraps` member set equals exactly the members with `inherited = false` after entry n-1 (possibly empty), and each wrap's `key_id`/`key_gen` equals that member's record as updated by `account-key` entries | E-6.4 (L2) |
| K6 | `HistoryBridge.wraps` member set equals exactly the members with `inherited = false` and `first_epoch < epoch` after entry n-1 (possibly empty), with the K5 `key_id`/`key_gen` rule. Inherited members never receive bridge wraps; they recover through `HistoryBridge.parent_wrap` | E-6.4 (L2), E-2.9 item 4 |
| K7 | `EpochBody.parent_wrap` non-null iff genesis `parent` non-null; in an epoch with a `HistoryBridge`, `HistoryBridge.parent_wrap` non-null iff genesis `parent` non-null | E-6.3, E-2.9 item 5 |
| K8 | A `MemberChange` keeps the existing record's `inherited` value (and member, kind) | E-6.3, E-21.2 (L2 in `apply`) |
| K9 | Classification of a direct `MemberAdd` by `wraps` alone (encoding.md E-6.4, applied by `KeyringState::apply`; with or without an invite, SI-40, machines, links). `wraps = []` → **history-less**: `record.first_epoch` = the next epoch (current epoch at n-1, plus 1), and the entry is immediately followed by an `epoch` entry with a `HistoryBridge` and a non-null `mount_public` (K4); `pending_epoch()` is true until then (E-21.2). `wraps` non-empty → **with history**: `wraps` MUST contain a `sek` `KeyWrap` for the epoch current at entry n-1. When `invite_id` is non-null, `wraps = []` iff that invite's `with_history = false` (L2 in `apply`, using the invite it holds) | E-6.4 (L2), E-2.9 item 6 |
| K10 | Account-key references (encoding.md E-6.2/E-6.4). For every person or machine `MemberRecord` (genesis members, `member` add, `member` change) and every `account-key` entry, with `st` = the subject's current `AccountState`: `chain_len <= st.len()`; (`key_id`, `key_gen`) is a generation present in the subject's chain at prefix `chain_len` (the key's `KeyGeneration` with `generation == key_gen` has `introduced_n < chain_len`); for `account-key`, `AccountKeyBody.public` equals that generation's `public`. Every KEM wrap to a member uses the public key from the verified chain (`AccountState::generation_at`), never the keyring body. Server-only (needs the subject's chain); client L2 per client.md C-8.2 (`KeyringRule`) | E-6.2, E-6.4 (L2) |
| K11 | Links are never inherited: a `MemberRecord` with `kind = "link"` and `inherited = true` (in a genesis or a `member` add/change) is rejected | E-6.4 (cross-space rule), S-9.3.2 |

K4-K9 are the server-checkable L2 rules of E-6.4 / E-2.9 items 2-6, all run by E-21's
`KeyringState::apply` (plus `pending_epoch()` at the end of the request, S-9.3 step 8);
the server adds nothing of its own except the cross-space part of K4 for inherited copies,
which needs the whole request (S-9.3.2), K10 (needs the subject's account chain), K11 (which
`apply` may also enforce) and the genesis copy rule of a mounted space (below; needs the
parent's state). The server checks `ParentWrap` at L1 (K1,
K2) and, since implementation note server-review-1 (SEC-2), also runs the deterministic
parent key genuineness rule of encoding.md E-6.4 (L2) against the parent's keyring as left
by the whole request: `EpochBody.parent_wrap.mount_public` (and a bridge's) is the
parent's genesis `mount_public` or some `EpochBody.mount_public` of the parent, not older
in the parent's keyring order than the key of the space's previous `ParentWrap`; else
`invalid_request`. Mount public keys are public, so a member of S′ who cannot read the
parent can still write epochs (spec 7.5). The per-kind rules below are the server-only
rules that need server tables.

`genesis` (n = 0; also via `POST /v1/spaces`, S-10.5.1):
- `space_id == proto::space_id(genesis_bytes)` (spec 6.1) and the space does not exist;
  `prev` zero, `log_seq = 0`, `log_head` zero; else `invalid_request`.
- Namespace valid (S-9.12.1) else `invalid_request`. Minimum suite supported by the
  instance (`{1}`) else `suite_rejected`.
- Owner is an existing active `person` account (machines cannot own: spec 7.9 roles) else
  `invalid_request`.
- No parent: signer account == owner, else `not_admin`. Accepted through
  `POST /v1/spaces` and, identically, inside a KeyringAppend.
- With parent P (mounted space, spec 7.5): P exists and is active; `namespace == P.namespace`
  (spec 6.1 MUST) else `invalid_request`; `owner == P.owner` (SI-10) else
  `invalid_request`; the signer is an admin or owner of P (current state) else `not_admin`;
  mount depth (root = 0) ≤ 16. Only allowed inside a KeyringAppend.
  **Membership copy** (spec 7.5 step 1; encoding.md E-6.4): `GenesisBody.members` MUST
  contain exactly the parent's current person and machine members (P's state as left by
  the request's entries before this genesis; links excluded, K11), each with
  `inherited = true`, `first_epoch = 0`, and the same `member`, `kind`, `role`, `key_id`,
  `key_gen`, `chain_len`, `checkpointer`, `byte_limit` and `expires` as P's record (P's
  owner record keeps role `owner`, which is S′'s single owner). Any missing, extra or
  differing record → `invalid_request`. P's person and machine members are then exactly
  the members of S′, so
  `authorize_space` answers their reads, and epoch 0 of a mounted space has `wraps = []`
  (K5).
  The copies are not checked for account status or machine expiry, since they grant
  nothing the parent does not already hold (note server-spaces-3).
- Every genesis member record passes K10 (account-key references) and K11 (no inherited
  link; with or without parent); a genesis link's `bearer_hash` must be absent from
  `link_token` (as for a link add).
- The next entry of this space in the same request MUST be `epoch` 0 at n = 1
  (API "first two keyring entries") else `invalid_request`.
- Effects on rows: `space`, `space_head{seq 0, head zero, oldest_seq 1, ..}`,
  `space_by_owner`, `space_child[P, S]`, `ns_spaces[ns] += 1`, members from the genesis
  member list (`member`, `account_space`, `link_token`).
- Inherited members of a mounted space (promotion, spec 7.5) appear **only** in
  `GenesisBody.members` with `inherited = true`; the request carries no separate `member`
  entries for them (a `member` add for one of them is "already a member" →
  `invalid_request`).

`epoch`: number == current epoch + 1 (0 for n = 1) else `invalid_request`. Wraps are
validated by checklist K5 (exact set of non-inherited members with matching
`key_id`/`key_gen`; `EpochBody.wraps` is `[* MemberWrap]`, so an empty list is valid iff
that set is empty — a mounted space's epoch 0 always has `wraps = []` because its genesis
members are exactly P's inherited copies, plus `parent_wrap`), K6 (bridge wraps, non-inherited only) and K7
(`parent_wrap` and bridge `parent_wrap` presence); K4 requires a non-null `mount_public`
in every epoch with a `HistoryBridge` and every epoch ending a removal run. `P-3 Applied::Epoch.recipients` is the wrap
member set. Store `space_head.epoch`.

`invite`:
- Create: `invite_id` not present in `invite` (instance-wide; `GET /v1/invites/{id}` is
  global) else `invalid_request`; email 3..=254 bytes containing exactly one `@`; role ∈
  {reader, writer, admin}; `now < expiry <= now + 90 days` else `invalid_request`. Insert
  `invite{status: pending, email_lc: ascii_lowercase(email), self_delivered: has verification
  key, inviter: signer account, keyring_n: n}`, `invite_by_space`, `invite_by_email`.
- Cancel: names an invite of this space with status pending or accepted → `cancelled`;
  otherwise `invalid_request`.

`member` (action add / remove / change-role; subject kind person / machine / link):
- add person: subject account exists, is active and `kind = person`; the record passes K10
  against the subject's current `AccountState`; not already a member. If the body's
  `invite_id` (encoding.md `MemberAdd.invite_id`) is non-null, it MUST name an invite of
  this space with status `accepted` (not expired) whose `acceptance.account_id ==
  subject` and whose role equals the added role, else `invalid_request`; that invite
  becomes `completed`. If null (inherited copies, or an admin adding without invitation,
  SI-40), any `accepted` invite of this space with `acceptance.account_id == subject` is
  set `completed` (API Invitations status).
- A direct machine addition (§7.9) requires an active machine account owned
  by the signer. The signer's account chain must register the machine without
  revoking it. Inherited additions rely on the registration checked in the
  ancestor. Require a reader or writer role, future expiry and a valid K10
  key reference. Only machine writers can receive explicit checkpoint
  permission. Reject invalid additions with `invalid_request`.
- add link: role ∈ {reader, writer} (writer links cannot append in M1, SI-8);
  `inherited = false` (K11; links are never propagated, S-9.3.2); `link_token[bearer_hash]`
  absent (one space per bearer) else `invalid_request`; insert `link_token[bearer_hash]`.
- change (person, machine): the new record passes K10 against the subject's current chain.
- remove: subject is a current member and not the owner (spec 7.2) else `invalid_request`.
  Delete `member`, `account_space`, `link_token`; kill the subject's realtime
  subscriptions to this space (S-11.6). Sessions are not revoked.
- change-role: subject is a current member, not the owner; new role ∈ {reader, writer,
  admin} (machine: reader/writer only).
- `writer_limit`, `checkpointer`, `expiry` stored in `member`.

`account-key`: subject is the signer's own account and a current member; the body passes
K10 (`chain_len <= len`, (`key_id`, `key_gen`) present at prefix `chain_len`, `public` equal
to the chain's public key for that generation). Update `member.key_id`.

`policy`: no server action.

`checkpoint` (spec 6.7): `seq <= head.seq` (before this request's batches); `seq = 0`
requires `head` zero; otherwise `log[space, seq]` must be retained and its head equal
`head`; else `invalid_request`. `mstate[owner, manifest_id]` complete else
`missing_chunk`; `CheckpointBody.edges_hash == mstate[owner, manifest_id].edges_hash`
(encoding.md E-6.3, E-17 #11; the client fills it with `edges_hash([root page
chunk_id])`) else `invalid_request`. The manifest must be reachable by the signer: either
`manifest_space[owner, manifest_id, space]` exists or some `manifest_space[owner,
manifest_id, T]` names a space T of which the signer is a current member (a promotion
registers S′'s `CheckpointRoot` through the parent, SI-10) else `missing_chunk`. Insert
`checkpoint[space, n] = {.., signed_ms: now, released: false}` and
`ref_manifest(space, manifest_id)` (S-9.4.4; checkpoints are references, SI-12).

#### S-9.3.2 Membership propagation

Let a **change** be a `member` entry. Its directness is derived, not a body field
(`MemberRemove` has none):
- `MemberAdd` / `MemberChange`: `record.inherited` (a `MemberChange` must keep the existing
  record's value, K8);
- `MemberRemove`: the `inherited` flag of the removed member's current record in that
  space as of entry n-1, i.e. `Applied::MemberRemove { before }.before.inherited`
  (encoding.md E-21.2).

`desc(T)` = spaces mounted beneath T transitively, as of the end of the request (existing
`space_child` rows plus genesis entries in the request).

**Scope: person and machine members only.** Links are never inherited (encoding.md E-6.4
cross-space rule; K11): a link add, change or remove in T requires nothing in `desc(T)`, an
inherited change whose subject is a link is `invalid_request`, and promotion genesis copies
only P's person and machine members (S-9.3.1). Removing a link from T is still a removal
run in T, so T's following epoch rotates T's mount key (K4); the client re-keys every
descendant in the same request with an epoch entry and no removal entry (client.md C-14.3),
unchanged from before. The server neither requires nor rejects those descendant epochs
(see CL-16). `link_token` stays one space per bearer.

- For every direct change of a person or machine member in space T at request position i, and every D ∈ desc(T): there
  MUST be an inherited change in D with the same subject, action and role — unless D's
  genesis is in this request at a position > i (its genesis member list already reflects
  the change). For a remove or change-role this applies only where the subject's record
  in D is inherited (a subject that is a direct member of D keeps its direct record and is
  not touched by propagation) and no space between T and D holds a direct record of the
  subject. Such a nearer grant governs D instead (note server-spaces-3). Missing →
  `invalid_request` (spec 7.4 step 5: "MUST reject a membership change that omits a mounted
  descendant").
- Every inherited change in D MUST match a direct change (same subject, action, role) in some
  ancestor of D in this request, else `invalid_request`. An inherited add or change may
  instead set the role of the subject's nearest direct grant when the request changes a
  direct record of the subject in an ancestor. No inherited role may exceed that grant's
  (note server-spaces-3). An inherited add may also follow a removal of the subject from D
  in the same request, if its role, expiry, byte limit and checkpoint permission equal
  both the parent's record of the subject and that nearest direct grant.
- A direct remove or change-role of a member whose current record in that space has
  `inherited = true` → `invalid_request` (spec 7.5 inherited admins "cannot be removed
  there"). With the derivation above, a remove of an inherited member is always an
  inherited change, so it must match an ancestor change (previous rule).
- **History-less adds into descendants** (spec 4.4; encoding.md E-6.3/E-6.4). If the
  direct change in T is a `MemberAdd` without history (K9), each matching inherited
  `MemberAdd` in D MUST be immediately followed, in D's entry sequence within the request,
  by a history-break `epoch` entry of D (new SEK, DK carried forward, non-null
  `mount_public`, `parent_wrap` to the parent's new mount key, and a `HistoryBridge` whose
  `parent_wrap` wraps the bridge key with `BridgeKeyToParentMount` to the parent's
  previous mount key; K4, K6, K7). Missing → `invalid_request`. Without this, the new
  member would unwrap the parent's carried-forward mount seed and read every earlier
  `ParentWrap` of D. This request-level check covers presence and adjacency; the non-null
  `mount_public` of D's break epoch is the single-space K4 rule that `apply` on D enforces
  for every `HistoryBridge` epoch (clients check it too). Which parent key each wrap
  targets is client L2 (S-9.3.1 note after the checklist).

#### S-9.3.3 Promotion requests (spec 7.5)

Shape of the one `POST /v1/keyring` that promotes node X of parent P into S′ (agreed with
client.md C-14.2 and prolly-tree.md PT-8.7); the server needs no promotion-specific code
beyond S-9.2, S-9.3 and S-9.3.1, and this section states how they combine.

Before the commit (separate calls, all through `/v1/spaces/{P}/...`, SI-10): reserve,
upload and register edges of the seq-0 checkpoint's pages and its `CheckpointRoot`. The
pages are new manifests of owner O (= P's owner = S′'s owner); `mstate` and
`manifest_space[O, M, P]` exist at commit time.

Let D = X and its **live** (not deleted) descendants (client.md C-14.2 step 1). Deleted
descendants are not carried into S′; they stay in P behind their `moved`/`tombstone`
history.

Request:
- **Entries**: exactly three, `[genesis′, epoch 0′, checkpoint′]`: `genesis′` (parent P;
  `GenesisBody.members` = exactly P's current person and machine members, copied with
  `inherited = true`, `first_epoch = 0` and otherwise identical fields; P's links stay on
  P; S-9.3.1 membership copy, K1, K10, K11), `epoch 0′` (`wraps = []`, K5;
  `parent_wrap` to P's mount key, with its `mount_public`), `checkpoint′` (`seq 0`, head
  zero, `edges_hash` of the `CheckpointRoot`). No separate `member` entries. The seq-0
  tree holds X as ROOT plus the rest of D (structure, names and metadata only, **no
  heads**).
- **S′ batches** (one or more): signed with `keyring_len` = S′'s entry count in this
  request (3: genesis, epoch 0, checkpoint), `seen = (0, HEAD_0)`, `device_seq` 1, 2, …; one
  `version` op per current content head of every node in D: S′ `node_tag`, the same
  `manifest_id` and `edges_hash` as the parent head, `parents = []`, FK wrapped under S′
  epoch 0. They make the content readable in S′ (`space_manifest[S′, M]`, S-9.4.7) and
  keep it referenced after the parent's superseded versions age out.
- **P batches** (one or more): the `mount` op, one `moved` op per node in D (`parents` =
  its current heads, empty for a node without versions such as a folder; S-9.2.1 B4), and
  the `tree` delete, possibly spread over several batches (1 MiB each).
- `expect = {P: head}`, optional `lease_id`. Request limits of S-9.3: ≤ 256 batches and
  `len(cbor(KeyringAppend)) <= 33,554,432` bytes (the byte limit binds first, at about 31
  full batches); a larger subtree fails on the client with `Error::TxTooLarge`.

Server processing, in S-9.3 order:
1. Entries apply first (step 6): S′ exists with epoch 0 and its checkpoint; the
   checkpoint's `CheckpointRoot` resolves through `manifest_space[O, root, P]` (S-9.3.1
   `checkpoint`).
2. Batches commit in array order (step 9). An S′ batch passes S-9.2 because: the signer is
   an admin/owner of P, hence an inherited member of S′ (`authorize_space(Write)`);
   `expected_keyring_len` = 3; `seen_seq = 0 <= 0` with `seen_head = HEAD_0`; epoch 0 is current; each version op's
   `check_manifest_ref(O, S′, M, edges_hash, account)` finds `mstate[O, M]` complete with
   that `edges_hash` and `manifest_space[O, M, P]` with the account a member of P (same
   owner, member of both spaces, spec 10.4); `parents = []` supersede nothing.
3. Because `versions: none` pruning is deferred to the end of the request (S-9.2 step 12),
   the parent's `moved` ops cannot remove the parent references (and with them
   `manifest_space[O, M, P]`) before an S′ batch later in the array has referenced M. The
   client SHOULD still list S′ batches before P batches.
4. Everything commits or nothing does; `Keyring` and `Batches` events for P and S′ follow
   in ascending `space_id` order (step 11).

### S-9.4 Chunks, manifests, edges, refcounts (spec 10.1, 10.4, 8.5)

All storage state is per owner account `O` = owner of the space the request names
(SI-11). Chunk bytes are stored once per `chunk_id` (`blob`).

#### S-9.4.1 Owner-chunk states

| State | Condition | Counted against quota |
| --- | --- | --- |
| staged | `owner_chunk` exists, `chunk_ref = 0`, `del_ms = None` | yes |
| referenced | `chunk_ref > 0` (then `del_ms = None`) | yes |
| marked | `chunk_ref = 0`, `del_ms = Some(t)` | no |

`charge(O, row)`: `ns_used[O, row.namespace] += size`, `writer_used[row.space_id,
row.writer] += size`. `uncharge` is the inverse. Transitions:
- staging a new chunk → staged, charge.
- staging a marked chunk → clear mark (remove `owner_chunk_del` index), staged with
  `staged_ms = now`, charge.
- `chunk_ref` 0 → 1 while marked (edge registration, spec 10.4 "clear any deletion mark")
  → clear mark, charge.
- `chunk_ref` 1 → 0 → if `mstate[O, C]` exists (the chunk is itself a manifest that still
  has state) do nothing; else mark: `del_ms = now`, `owner_chunk_del[now, O, C]`, uncharge
  ("Its bytes stop counting against quota at once", spec 8.5).
- staged expiry (S-12.2) and grace expiry delete the row (S-9.4.5).

#### S-9.4.2 Edge registration (one slice = one transaction)

Input `EdgesRequest{offset, chunk_ids, final, edges_hash?}` for `(space S, manifest M)`,
`1 <= len(chunk_ids) <= 5000` (empty allowed only with `final` and offset 0 for an
edge-less inline manifest). Steps:

1. `authorize_space(S, Write)`.
2. `st = mstate[O, M]`.
   - `offset == 0`: `edges_hash` required (else `invalid_request`). If `st` absent: create
     `{edges_hash, received: 0, complete: false, live: false, space_id: S, created_ms: now}`,
     `mstate_pending[now, O, M]`, `manifest_space[O, M, S]`. If present with a different
     `edges_hash` → `invalid_request`.
   - `offset > 0`: `st` must exist else `invalid_request` ("slice out of order").
3. If `offset + len <= st.received`: idempotent resend — every ID must equal
   `medge[O, M, offset+i]` (else `invalid_request`); return current state.
   Else `offset == st.received` required (else `invalid_request`); and `st.complete`
   must be false.
4. For each `C` (in order): `owner_chunk[O, C]` must exist (staged, referenced or marked)
   else the whole slice fails with `missing_chunk` (detail names the first missing ID).
   `medge[O, M, offset+i] = C`; `medge_set[O, M, C] += 1`; `medge_rev[O, C, M] += 1`;
   `chunk_ref[O, C] += 1`
   (atomic ADD) with the 0→1 transition of S-9.4.1; `space_chunk[S, C]`, `chunk_space[C, S]`.
5. `st.received += len`. Total `received <= 16,777,216` else `invalid_request`.
6. If `final`: `owner_chunk[O, M]` (the manifest's own chunk) must exist else
   `missing_chunk`; `owner_chunk[O, M].size <= 4,194,304` (`max_manifest_bytes`, API;
   chunker.md C-13.1) else `invalid_request` (same rollback as an `edges_hash` mismatch
   below: `manifest_drop[O, M]`, commit, return the error); recompute `proto::edges_hash(all medge[O, M, 0..received] in order)`
   (P-8). Equal → `complete = true`. Not equal → do not apply this slice; instead insert
   `manifest_drop[O, M]` (rollback of the earlier slices by the worker), commit that, and
   return `invalid_request` (spec 10.4 step 2).
7. Response `{state: complete ? "ready" : "pending", received}`.

#### S-9.4.3 Staging (per chunk, one transaction; spec 10.1, 11.2 step 5)

Precondition: the bytes hash to `chunk_id` (checked while streaming) and the blob is stored
(`BlobStore::put`, idempotent). Under the chunk stripe lock:
1. Reservation row still valid (`expires_ms > now`) and `consumed + size <= bytes` else
   `reservation_exceeded` (spec 11.2 step 4).
2. `blob[C]`: absent → insert `{size, owners: 0}`.
3. `owner_chunk[O, C]`: absent → insert `{size, space_id: S, namespace, writer, staged_ms:
   now, del_ms: None}`, `chunk_owner[C, O]`, `owner_chunk_staged[now, O, C]`,
   `blob.owners += 1`, charge (new → reservation becomes usage). Marked → revive (S-9.4.1).
   Staged/referenced → no charge ("released for the rest").
4. `reservation.consumed += size`; `acct_reserved[O]`, `ns_reserved[O, ns]`,
   `writer_reserved[S, writer]` −= size.
5. `space_chunk[S, C]`, `chunk_space[C, S]`.

#### S-9.4.4 Manifest references

`ref_manifest(S, M)`: `space_manifest[S, M] += 1`; on 0→1: `mroot[O, M] += 1`,
`manifest_space[O, M, S]`; set `mstate.live = true` and delete its `mstate_pending` index
row (spec 10.4 step 3 "marks the manifest live").

`unref_manifest(S, M)`: `space_manifest[S, M] -= 1`; on 1→0: `mroot[O, M] -= 1`, delete
`manifest_space[O, M, S]` unless `mstate.space_id == S`; if `mroot[O, M]` is now 0 and
`chunk_ref[O, M] == 0`: insert `manifest_drop[O, M]` (spec 8.5 "if no other version in any
space references its manifest, removes the manifest's edges").

#### S-9.4.5 Dropping a manifest (worker, S-12.2)

For `manifest_drop[O, M]`, per transaction of ≤ 5,000 edges: re-check `mroot[O, M] == 0`
and `chunk_ref[O, M] == 0` (if either became > 0, delete the queue row and stop: a new
reference revived it). Delete `medge[O, M, i]` from `next_index`, decrement `medge_set`,
`medge_rev` and `chunk_ref[O, C]` (with the 1→0 transition of S-9.4.1; a chunk C that is itself a
manifest with `mstate` and `mroot = 0` reaching 0 is enqueued in `manifest_drop` — the
cascade through sub-manifests and Prolly pages). After the last edge: delete `mstate`,
`mstate_pending`, all `manifest_space[O, M, *]`; then if `chunk_ref[O, M] == 0` mark the
manifest's own chunk (S-9.4.1).

#### S-9.4.6 What references a manifest

| Source | Released |
| --- | --- |
| `version` op with a manifest (via version record) | when retention removes the record (S-9.6) |
| `checkpoint` keyring entry | when the checkpoint is released (S-9.7.3) |
| other op kinds whose `plain` names a manifest (`snapshot`, `view`; P-5 `other_manifest_refs`) | at space purge only (SI-12) |
| an edge from another manifest of the same owner (sub-manifest, Prolly page, document snapshot) | when that manifest is dropped |

#### S-9.4.7 Read authorization (spec 10.3 step 2)

`readable(S, M)` ("the space holds a retained reference to M, directly or through a chain of
manifests", SI-12): true iff
- `space_manifest[S, M] > 0` (direct: version/snapshot/view op, or checkpoint entry), or
- `via = [M0..Mk]` is given, `space_manifest[S, M0] > 0`, `medge_set[O, M_i, M_{i+1}] > 0`
  for each i, and `medge_set[O, Mk, M] > 0` (`len(via) <= 64`), or
- otherwise, a breadth-first search upward from M through `medge_rev[O, M, *]` (parents
  P with an edge to M, each required to have `mstate[O, P]`) reaches some R with
  `space_manifest[S, R] > 0`, visiting at most 4,096 manifests and depth 64 (exceeding the
  bound → `not_found`).

For `ReadRequest{manifest_id: M, via?, chunks}` in space S (owner O):
1. `authorize_space(S, Read)` (Session or Link).
2. `readable(S, M)` else `not_found`.
3. Each requested chunk C: `C == M` (the manifest's own chunk, client.md SI-8,
   prolly-tree.md PT-4.3) or `medge_set[O, M, C] > 0`; else `not_found`.

The implicit upward search is what prolly-tree.md PT-4.3 expects (it reads a page with
`manifest_id` = its parent page and no path). `via` is an optional additive member that
makes the check O(depth) for clients that know the path; both MUST be supported.

### S-9.5 Quota, reservations, usage (spec 11, 14.5)

#### S-9.5.1 Inputs

- `quota(O)`: `account.quota_override` if set (tests, S-16), else the owner's plan quota
  (S-15; `plans[account.plan].quota`).
- `metered(ns, now)`: effective metering of ns (S-9.12.3) == `account`, and instance
  metering enabled.
- `ns_cap(O, ns)`: manifest `quota` (parsed, S-9.12.2) if the manifest is verified, else
  None; a plan MAY override (`plans[..].namespace_quota[ns]`).
- `account_used(O) = Σ ns_used[O, ns]` over namespaces with `metered(ns)`.
- `account_reserved(O) = Σ ns_reserved[O, ns]` over the same metered namespaces.
- `writer_limit(S, W)`: `member[S, W].writer_limit`.

#### S-9.5.2 Reservation (one transaction, spec 11.2 steps 1-3)

`bytes` in 1..=1,073,741,824 else `invalid_request`. With `O` = owner, `ns` = namespace of S:
1. If `metered(ns)` and `account_used(O) + account_reserved(O) + N > quota(O)` →
   `quota_exceeded`.
2. If `ns_cap` set and `ns_used[O, ns] + ns_reserved[O, ns] + N > cap` → `quota_exceeded`.
3. If `writer_limit` set and `writer_used[S, W] + writer_reserved[S, W] + N > limit` →
   `quota_exceeded`.
4. `writer_reserved[S, W] + N > 1 GiB` → `rate_limited` with `retry_after = 60` (spec 11.2
   step 3). The previous check enforces a lower remaining limit. The bytes of
   interrupted uploads stay reserved until the writer completes the upload or the
   reservation expires. The request can succeed later. The same cap applies to
   `POST .../commit`.
5. Insert `reservation{.., expires_ms: now + DAY}`, `reservation_expiry`, add N to
   `acct_reserved[O]`, `ns_reserved[O, ns]`, `writer_reserved[S, W]`.

Expiry (S-12.1) subtracts `bytes - consumed` from the three counters and deletes the row.

#### S-9.5.3 Over quota

`over_quota(S, W)` = any of: `metered(ns) && account_used(O) >= quota(O)`;
`ns_cap` set and `ns_used[O, ns] >= cap`; writer limit set and `writer_used[S, W] >=
limit`.

#### S-9.5.4 Batches while over quota (spec 11.4)

If `over_quota(S, batch.account)` is false, accept. Otherwise accept iff:
- the batch is **free** (no quota and no allowance charge; spec 11.4 "tombstones and version
  removals MUST be accepted"; an `objection` protects integrity): every op is a
  `tombstone`, an `objection`, or a `tree` op with `len(ct) == 256` whose `node_tag`
  equals the `node_tag` of a `tombstone` op in the same batch (the tree delete that
  prolly-tree.md PT-7.4 and client.md C-10.5 put in the same batch as the tombstone), or
- every op's canonical encoded length is < 4,096 B and
  `overquota_day[S, floor(now/DAY)] + len(batch) <= 1,048,576` (then add it, S-9.2 step 14).

Otherwise `quota_exceeded`. A free batch adds nothing to `overquota_day`. Required test
(spec 11.4): with the space over quota and the day's 1 MiB allowance used up, a client
`delete()` batch (tombstone + its tree delete, same `node_tag`) still commits, and a batch
adding any other op does not (client.md E-22 asserts the same end to end).
Keyring entries are always accepted regardless of quota (a
membership change or revocation must never be blocked by quota). `POST /v1/spaces`
rejects with `quota_exceeded` if `over_quota(new space's ns, owner)` for the owner.

### S-9.6 Retention (spec 8.5)

#### S-9.6.1 Policy

`Retention{versions: None | [VersionRule], trash_days}` (API Namespaces). Effective policy
of a space: S-9.12.4.

#### S-9.6.2 Evaluation of one node (deterministic)

Input: all `version[S, node_tag, *]` records `R`, policy `P`, `now`.
- Heads `H` = records with `superseded == false`. `deleted` = every head has kind
  `tombstone`. (`moved` heads are not deletions: spec 8.5 "Moved nodes follow the version
  policy, not the trash rule".)
- If `deleted` and `now >= max(committed_ms of H) + P.trash_days * DAY` → remove all
  records of the node. (With `versions: none`, `trash_days` is 0.)
- Else, non-heads `N = R \ H`:
  - `versions: none` → remove all of `N`.
  - Rules: phase i covers ages `[start_i, start_i + for_days_i * DAY)` with `start_0 = 0`,
    `start_{i+1} = start_i + for_days_i * DAY`; `for_days = null` means unbounded (only
    allowed in the last rule; otherwise the manifest's retention is invalid, S-9.12.2).
    `age = now - committed_ms`. Per phase: `all` keeps all; `daily` groups by UTC day
    `floor(committed_ms / DAY)` and keeps the record with the greatest `(seq, op)` per group;
    `monthly` groups by UTC `(year, month)` of `committed_ms` and keeps the greatest per
    group. Records older than the end of the last (bounded) phase are removed.
  - Heads are never removed (spec 8.5 "MUST NOT remove a head ... unless the node is deleted").

Protocol default (spec 8.5, API): `[{all, 30}, {daily, 365}, {monthly, null}]`,
`trash_days: 30`.

#### S-9.6.3 Removing a record

`remove_record`: delete `version[...]` and `version_id[...]`; if it has a manifest →
`unref_manifest(S, M)`. Superseded flags of other records are unchanged (removal never
creates heads).

#### S-9.6.4 Pass

For a due space (S-12.1), scan `version[S, ..]` from `retention_cursor.after` in
pages of 1,000 records. Extend a page to the node's end so each node is evaluated
as a whole. A superseded version or tombstone can make a node prunable. Visit
changed spaces and schedule the earliest future removal found on the pass.
Read-only pages save progress every 64 pages. Pages with removals commit their
progress with the changes. The cursor records the starting log sequence, policy
digest and next deadline. Recheck the inputs before settling a pass. If they
changed, revisit earlier nodes. Reset the cursor when the pass completes.

New work touches the space's scheduling slot in the same transaction. Changes to
the owner plan schedule the owner's spaces for evaluation. Compare configuration
and namespace policy digests during maintenance so an updated policy also reaches
spaces with no new commits.

### S-9.7 Checkpoints and truncation (spec 6.7)

#### S-9.7.1 Positions

`position[S, D] = {account, seq: max(old, presented), at_ms: now}` is written when a
device of a current member presents a position: `SUBSCRIBE` (per space), `GET .../log`
`after`, and a committed batch's `seen_seq`. Links record nothing.

#### S-9.7.2 Truncation point

New checkpoints schedule evaluation. Revisit the space when the objection window
ends or relevant devices age out. A position advance or membership removal can
bring a pending evaluation forward. Apply the following rules to S at `now`.
- `ckpt_floor` = max `seq` over `checkpoint[S, *]` rows with `signed_ms + 7*DAY <= now`, not
  released, and no `objection[S, n, *]` rows. None → no truncation.
- `dev_floor` = min `seq` over `position[S, D]` with `at_ms >= now - 90*DAY` whose
  `account` is still a member of S; none → +∞.
- `t = min(ckpt_floor, dev_floor)`. If `t >= oldest_seq`: delete `log[S, oldest_seq..=t]`
  (never `log_head`, which stays for the S-9.2 step 10 `seen_head` check until purge)
  (and their `devbatch` rows, found from the decoded batch's device/device_seq), in
  transactions of up to 1,000 batches or 16 MiB of values (always include the first),
  then uncharge their bytes (`ns_used[O, ns]`,
  `writer_used[S, LogRow.account_id]`); set `oldest_seq = t + 1`. Lock the space's
  sequencer (S-2.3) separately for each transaction so waiting commits
  go in between. Each transaction evaluates these rules again. Truncation is disabled
  when `truncation.enabled = false`.

#### S-9.7.3 Retained checkpoints

A checkpoint row is retained while it is the newest (greatest `n`) of the space or
`seq + 1 >= oldest_seq`. Otherwise the truncation pass sets `released = true`, deletes its
objections and calls `unref_manifest(S, manifest_id)`. `GET .../checkpoints` lists
unreleased rows.

### S-9.8 Chunk reads

S-9.4.7 decides authorization; bytes per S-10.6.5.

### S-9.9 Invitations (spec 7.4)

- **Expiry status:** an invite whose status is `pending` or `accepted` and
  `expires_ms <= now` is reported as `expired` (status is computed at read time; stored
  status is not changed).
- **Email comparison:** both sides ASCII-lowercased, otherwise byte-exact (no Unicode
  folding, no dot or plus stripping). The session's email is `SessionRow.email`, set only
  from an ID token with `email_verified = true` (spec 14.2: "verified email claim is used
  for invitations").
- **Accept** (S-10.7.3). **Completion:** S-9.3.1 member add.
- **Removed device or reset account.** An `accepted` invitation returns to
  `pending` if the accepting account was reset, or if the device that signed
  the acceptance was removed or lost the selected key. The server checks this
  when it reads the invitation. The next send or acceptance updates the stored
  row. A temporary account suspension keeps the acceptance in place.
- **Delivery link:** `{public_url}/invite/{invite_id hex}`.

### S-9.10 Accounts

#### S-9.10.1 Chain append rules (API Accounts)

`append_chain(principal, account, entry_bytes)`:
1. Decode canonical (`ChainEntry::decode_canonical`) else `invalid_request`.
2. Authorization: Session → `session.account_id == account` else `unauthorized`.
   ID token (header) → identity bound to `account` else `unauthorized`; and the entry must
   be one of: (a) `enroll-device` with empty `grants` whose `signer` is the new device
   itself (self-enrollment); (b) `enroll-device` with `signer = "master"` (recovery);
   (c) `add-key` whose signer device was enrolled by the entry at `n - 1` and that entry
   was itself case (a) (the self-enrolled device's own key, API "together with its
   add-key"). Otherwise `unauthorized`.
3. `n == len` and `prev == head` else: if `chain[account, n]` exists byte-identical →
   idempotent, return `{n, hash}`; else `chain_conflict`.
4. `AccountState::apply` (P-2): signature, suite, who-may-sign per the API table, and the
   L1 identifier rules (encoding.md E-4: a `device_id` introduced by `create` or
   `enroll-device` MUST equal `ids::device_id(dsig_public, dkem_public)` =
   `H("fsync device id v1" || u32le(len(dsig)) || dsig || dkem)[0..16]`; `key_id`
   recomputed from `public`) → failures `unauthorized` (signer may not sign) or
   `invalid_request` (malformed, including a non-derived `device_id`).
5. Store `chain`, `chain_state`. Side effects by kind:
   - `enroll-device` rejects device ID reuse between an owner and its
     machine accounts in either direction. For an accepted entry, any
     `enrollment` of this account with that `device_id` and status
     `pending` → `approved`. Via ID token: `device_signin[account, device] = now`.
   - `remove-device`: delete every session of that device (`session_by_device` scan) and
     close its realtime connections (effect).
   - `revoke-machine` ends the machine account's sessions and connections
     only when the machine itself identifies this signer’s account as owner.
     Administrators remove grants and rotate space keys separately (§7.9).
   - `register-machine`, `add-key`, `grant-key`, `rotate-key`, `master-key`: none.
6. Response `{n, hash: hex(chain_entry_hash)}` (P-7).

Not enforced (cannot be, one entry per call): spec 4.2 "Removing a device MUST rotate
every account key it held" (SI-28).

#### S-9.10.2 Reset (spec 14.2, API)

- Start: `reset_requested_ms = now`, `reset_effective_ms = now + 7*DAY` (idempotent while
  pending: return the existing pair). Effects: `NOTIFY reset_started` to the account's
  connections, mail to the verified account email.
- Suspension takes a pending reset out of the deadline index. Restore keeps the original
  request time, sets the deadline to `max(reset_effective_ms, now + 7*DAY)`, reindexes
  it and records the audit event together. Repeat the start notifications after commit.
- Cancel: primary-key holder; clears both fields; mail "reset cancelled". When a reset was
  pending, `NOTIFY reset_started` again in the same transaction. The kind is reused because
  devices only read `/v1/me` on it, and a new one could not be decoded by a replica that
  still runs an older version.
- Worker at `reset_effective_ms <= now`: delete `identity[issuer, subject]`; write
  `identity_reset[issuer, subject] = {effective_ms}`; `status = reset`; delete all the
  account's sessions and pending enrollments; close connections. Then, when
  `now >= reset_effective_ms + 30*DAY`, mark every space with `owner = account` deleted
  (S-10.5.10 semantics; purged 30 days after that).
- `status = reset` is final. `GET /v1/accounts/{id}/chain` with an ID token of the identity
  that owned the account answers `unauthorized` with kind `account_reset`, also after that
  identity created a new account. A device deletes its keys on this answer (client.md
  C-18.11). Never add the kind to a refusal that can be undone (suspension, ended sessions,
  blocked device, failed ID token), and give any other identity the plain `unauthorized`.
- A reset account cannot open sessions (`unauthorized`) and its ID token identity is
  free for `POST /v1/accounts`, whose new row gets `prior_reset_ms` from
  `identity_reset`.

### S-9.11 Sessions (spec 14.2, API Sessions)

Signing input of `SessionProveRequest.sig`: crypto.md C-17.1 is normative byte for byte
(`u16_be(len(api)) || api || account_id || device_id || kem_ciphertext || client_nonce ||
server_nonce`, signed under context `fsync session v1`). The server verifies with
`fsync_crypto::session::verify_session` (proto's `auth::*` only forwards, S-18 P-9),
passing as `api` its configured `public_url`, byte for byte as served in discovery, and
`kem_ciphertext` as returned (incl. its suite byte).

Session key: crypto.md C-17.2, `K_sess = KDF(ss, "fsync session key v1", account_id ||
device_id || client_nonce || server_nonce)` (S-18 C-5).

Create (`POST /v1/sessions`):
1. Account exists (`not_found`), `status == active` (`unauthorized`).
2. Person: if `id_token` present: verify (S-13.3), else `unauthorized`, or `unavailable`
   while its issuer does not answer or Drive cannot read its account; `identity[iss,sub]`
   must map to this account else `unauthorized`; set `account.email/email_verified`
   and `device_signin[account, device] = now`. If absent: `device_signin[account, device]`
   must be `>= now - id_token_max_age` (default 30 days) else `signin_required` (SI-13).
   Machine: `id_token` must be absent (`invalid_request`); the owner account is active and
   its chain registers the machine and has not revoked it, else `unauthorized`.
3. Device current in the chain, else `unauthorized`. Its `DKem` public key from the chain.
4. `client_nonce` decodes to 32 B else `invalid_request`.
5. `(ct, ss) = dkem.encapsulate()?` (`KemPublicKey` from the chain, S-18 C-1); `server_nonce` random; store
   `pending_session[s_…]` with `email` = verified email of the token (or the account's
   stored verified email when no token was sent). Respond.

Prove (`POST /v1/sessions/{id}/prove`): pending exists and `now - created_ms <= 60,000`
else `unauthorized`; delete it (single use, also on failure); verify `sig` with the
device's `DSig` (device still current) else `unauthorized`; derive the key; insert
`session[blake3(token)] = {.., expires_ms: now + session_ttl}` (default 3,600 s, SI-1),
`session_by_device`. Respond `{session_token, expires_at}`.

### S-9.12 Namespaces and manifests (spec 14.3-14.5)

#### S-9.12.1 Namespace syntax

`^[a-z0-9-]+(\.[a-z0-9-]+)+$`, total length ≤ 253, each label 1..=63 chars, no label
starts or ends with `-`. Domain = labels reversed joined by `.`; manifest URL
`https://<domain>/.well-known/fsync-app.json`.

#### S-9.12.2 Fetching and parsing

```rust
pub trait ManifestFetcher: Send + Sync + 'static {
    /// GET the URL; Ok(Some(body)) for 200, Ok(None) for 404/410, Err otherwise.
    fn fetch(&self, url: &str) -> BoxFut<'_, Result<Option<Bytes>, FetchError>>;
}
pub struct HttpsManifestFetcher; // reqwest: https only, no redirects, 10 s timeout, 64 KiB cap
pub struct StaticManifestFetcher; // tests: HashMap<url, body>, settable at runtime
```

- Fetch only namespaces with `ns_spaces[ns] > 0` (avoids turning the public endpoint into
  an arbitrary fetcher). Triggers: space creation (kick), `GET /v1/namespaces/{ns}` when
  stale (synchronous, 5 s budget, falls back to cached state), and the refresh worker for
  rows with `fetched_ms <= now - 23 h`. Failed attempts are retried no sooner than 1 h
  after `attempt_ms`.
- Parse as JSON `Manifest` (API Namespaces); `verified = (namespace member == ns)`.
  Invalid sub-members are dropped individually: `retention` invalid (unknown `keep`,
  negative days, `null` not last) → ignored; `quota` not matching encoding.md E-15.4
  (`^(0|[1-9][0-9]*)(B|KiB|MiB|GiB|TiB)$`, must fit u64) → ignored.
- Cache: a fetched manifest is used for at most 24 h after `fetched_ms` (spec 14.4); after
  that it is treated as unfetched until a refresh succeeds.

#### S-9.12.3 Grants (spec 14.5; API Status: signed bytes undefined, SI-18)

Signed bytes: encoding.md E-14.6 (`ctx("fsync manifest grant v1") ||
cbor(GrantSigned{quota: parsed uint or null, key_id, expires, trusted, metering,
namespace})`), built by proto (P-9 `grant_sig_input`). Signature: composite (suite
`MeteringKey.suite`, only 1 accepted) by the metering key whose `key_id` matches, verified
with `crypto::sig::verify`. A grant is valid iff the signature verifies, `expires` parses
as `YYYY-MM-DD`, and `now < (expires + 1 day) at 00:00:00Z` (E-14.6).
- `trusted` = verified ∧ valid grant ∧ `grant.trusted == true`.
- Effective `metering` = `none` iff instance metering is disabled, or (verified ∧
  manifest `metering == "none"` ∧ manifest `quota` valid ∧ valid grant); else `account`
  (spec 14.5: missing/invalid/expired grant → `account`; `none` MUST carry `quota`).

#### S-9.12.4 Effective retention

Precedence, first match: owner's plan `retention` → instance `retention` → verified
manifest `retention` → protocol default. Exception: if the verified manifest says
`versions: "none"`, the result is `{versions: "none", trash_days: 0}` whatever the plan or
instance says (spec 8.5 "that is final"). `GET /v1/namespaces/{ns}` reports the
instance-level result (no plan).

### S-9.13 Space deletion and purge

`DELETE /v1/spaces/{id}`: mark the space and every descendant (`space_child`, transitive)
`status = deleted, deleted_ms = now`; `ns_spaces -= 1` each; close subscriptions
(effect `Deleted` event). All calls then answer `not_found`. Purge worker (S-12.1) after
`deleted_ms + 30*DAY`, in transactions of ≤ 1,000 rows: unref every `space_manifest[S,*]`
(to 0), delete version/log/`log_head`/keyring/member/position/checkpoint/objection/invite/lease/
reservation (releasing reserved counters)/`space_chunk`/`chunk_space`/`writer_*` rows, the
space's usage share of log and keyring bytes (`ns_used -= Σ`), then `space`,
`space_head`, `keyring_state`, `space_child`, `space_by_owner`, `account_space` rows.

---

## S-10 HTTP calls

### S-10.0 Router

```
GET    /.well-known/fsync.json          discovery        (alias /.well-known/fsync)
POST   /v1/sessions                          sessions::create
POST   /v1/sessions/{session_id}/prove       sessions::prove
DELETE /v1/sessions/current                  sessions::delete
POST   /v1/accounts                          accounts::create
GET    /v1/me                                accounts::me
GET    /v1/accounts/{account_id}/chain       accounts::chain_get
POST   /v1/accounts/{account_id}/chain       accounts::chain_append
POST   /v1/enrollments                       enrollments::create
GET    /v1/enrollments                       enrollments::list
GET    /v1/enrollments/{enrollment_id}       enrollments::get
DELETE /v1/enrollments/{enrollment_id}       enrollments::decline
POST   /v1/recovery/master-blob              accounts::recovery_blob
PUT    /v1/me/master-blob                    accounts::put_blob
POST   /v1/me/reset                          accounts::reset_start
DELETE /v1/me/reset                          accounts::reset_cancel
GET    /v1/namespaces/{namespace}            namespaces::get
GET    /v1/me/usage                          namespaces::me_usage
GET    /v1/spaces/{space_id}/usage           namespaces::space_usage
POST   /v1/spaces                            spaces::create
GET    /v1/spaces                            spaces::list
GET    /v1/spaces/{space_id}                 spaces::get
DELETE /v1/spaces/{space_id}                 spaces::delete
GET    /v1/spaces/{space_id}/keyring         keyring::get
POST   /v1/keyring                           keyring::append
GET    /v1/spaces/{space_id}/log             log::get
POST   /v1/spaces/{space_id}/log             log::append
POST   /v1/spaces/{space_id}/lease           log::lease
GET    /v1/spaces/{space_id}/checkpoints     log::checkpoints
POST   /v1/spaces/{space_id}/invites/{invite_id}/send   invites::send
GET    /v1/invites/{invite_id}               invites::get
POST   /v1/invites/{invite_id}/accept        invites::accept
GET    /v1/spaces/{space_id}/invites         invites::list_space
GET    /v1/me/invites                        invites::list_mine
POST   /v1/spaces/{space_id}/reservations    storage::reserve
POST   /v1/spaces/{space_id}/chunks/have     storage::have
PUT    /v1/spaces/{space_id}/chunks          storage::upload
POST   /v1/spaces/{space_id}/manifests/{manifest_id}/edges   storage::edges
POST   /v1/spaces/{space_id}/chunks/read     storage::read
GET    /v1/realtime                          realtime::upgrade
GET    /invite/{invite_id}                   invites::page (minimal HTML, Public)
/oidc/*                                      oidc_dev (S-13.1), only when enabled
```

Every call below lists: **Auth**, **Steps**, **Response**, **Errors** (beyond
`invalid_request`, `unauthorized`, `rate_limited`, `internal`, `unavailable`, which any
call may return), **Enforces** (spec MUSTs). "txn" = one `run_write`.

### S-10.1 Discovery

`GET /.well-known/fsync.json` — Auth: Public. Response `InstanceDocument`:
`versions: ["1"]`, `api: cfg.public_url` (no trailing slash), `realtime: cfg.public_url +
"/v1/realtime"` (an `http(s)` URL; clients connect with `ws(s)` on the same host and path,
SI-21), `profile: "single-node"`, `issuers` = configured issuers, plus
`cfg.public_url + "/oidc"` when the dev issuer is enabled, `suites: [{id: 1, name:
"p384-mlkem768-mldsa65"}]`, `regions: ["default"]`, `limits: {max_batch_bytes: 1048576,
max_chunk_bytes: 4326434, max_manifest_bytes: 4194304, edge_slice: 5000,
min_pack_bytes: 0}`, `metering_keys` from config. `Cache-Control: max-age=300`.

(`max_chunk_bytes` = 2 + Padmé(4 + 4 MiB) + 66 × 16 = 2 + 4,325,376 + 1,056.)

### S-10.2 Sessions

**S-10.2.1 `POST /v1/sessions`** — Auth: Public (+ ID token in body for persons).
Body `SessionCreateRequest`. Steps: S-9.11 Create. Response 200
`{session_id, server_nonce, kem_ciphertext}`. Errors: `unauthorized`, `signin_required`,
`not_found`. Enforces: 14.2 (trusted issuer, identity bound, device current, machine
registered/not revoked, KEM to `DKem`).

**S-10.2.2 `POST /v1/sessions/{session_id}/prove`** — Auth: Public within 60 s. Body
`SessionProveRequest{sig}`. Steps: S-9.11 Prove. Response 200 `{session_token,
expires_at}`. Errors: `unauthorized`. Enforces: 14.2 (composite DSig over the transcript).

**S-10.2.3 `DELETE /v1/sessions/current`** — Auth: Session. txn: delete `session` and
`session_by_device`. Effect: close realtime connections opened under this session (4401).
Response 204.

### S-10.3 Accounts and recovery

**S-10.3.1 `POST /v1/accounts`** — two forms.
- Person (Auth: ID token): `AccountCreateRequest{id_token, entry, master_blob}`. txn:
  identity not bound (else `invalid_request`, "identity already has an account", with the
  additive Problem member `account_id: Hex` of the bound account, SI-47);
  `AccountState::genesis(entry)` (P-2: kind `create`, n 0, zero `account_id`/`prev`,
  signed by the first device, suite 1, first device's `device_id` derived per encoding.md
  E-4) else `invalid_request`/`suite_rejected`;
  `account_id = proto::account_id(entry_bytes)`; if `account` exists: identical `chain[A,0]`
  and identity bound to it → return it (idempotent), else `invalid_request`;
  `master_blob` 1..=16,384 B. Insert `account{kind: person, plan: cfg default, email from
  token (if verified), created_ms: now, prior_reset_ms: identity_reset[..]}`, `identity`,
  `chain[A,0]`, `chain_state`, `device_signin[A, first device] = now`, `email_index`.
- Machine (Auth: Session, primary-key holder of the owner; SI-9): body
  `{kind: "machine", entry: B64}`. Same genesis checks; the session account's chain must
  register the derived `account_id` and not have revoked it, else `invalid_request`.
  The signed genesis must name the session account as owner. Reject a machine
  using an owner device ID. An identical registration by the same owner
  returns the existing ID. A conflicting account is rejected.
  Insert `account{kind: machine, owner: session account, issuer/subject/email: ""}`, chain
  rows. No identity, no master blob.
- Response 200 `{account_id}`. Errors: `unauthorized`, `invalid_request`,
  `suite_rejected`. Enforces: 14.2 Binding (one identity ↔ one account), 4.2 account id.

**S-10.3.2 `GET /v1/me`** — Auth: Session. Response `Me` from `account`; `reset` is
`{requested_at, effective_at}` while pending, else `null`. Additive members (SI-22):
`kind: "person" | "machine"`, `owner: Hex | null`. Machine accounts return `""` for
`issuer`, `subject`, `email`.

**S-10.3.3 `GET /v1/accounts/{account_id}/chain`** — Auth: Session (any account may read
any chain); or ID token in `FSync-Id-Token` for the identity's own account (recovery and
self-enrollment need the chain before a session, SI-47); or Link (any chain: links verify
batch signers, client.md C-23.5 item 9). An ID token of another identity →
`unauthorized`; of a reset account's former identity → kind `account_reset` (S-9.10.2). Query `after` (u32; entries with `n > after`; absent → from 0). Response
`application/cbor-seq` of raw `chain` rows, at most 10,000 per response. Errors:
`not_found`.

**S-10.3.4 `POST /v1/accounts/{account_id}/chain`** — Auth: Session, or ID token in
`FSync-Id-Token` (cases of S-9.10.1 step 2). Body: one `ChainEntry`
(`application/cbor`). txn: S-9.10.1. Response 200 `ChainAppendResponse{n, hash}`. Errors:
`chain_conflict`, `unauthorized`, `invalid_request`, `not_found`. Enforces: API "signer may
sign that kind"; 4.2 Authority (through P-2).

**S-10.3.5 `POST /v1/enrollments`** — Auth: ID token (body). Body
`EnrollmentCreateRequest`. txn: identity bound to an active account else `not_found`;
`device_id` 16 B, not a current device of the account else `invalid_request`; public keys
parse (`crypto` decoders) else `invalid_request`; `device_id ==
proto::ids::device_id(dsig_public, dkem_public)` (encoding.md E-4 derivation) else
`invalid_request`; `namespace` valid; `requested_key` ∈
{own, primary}. Insert `enrollment{status: pending, code, expires_ms: now + 15 min}`.
Effect: `NOTIFY enrollment_requested` (ref = enrollment_id) to the account. Response 200
`{enrollment_id, code, expires_at, account_id}` (`account_id` additive, SI-47; also added
to every `Enrollment` object).

**S-10.3.6 `GET /v1/enrollments`** — Auth: Session. Lists this account's enrollments with
`expires_ms > now` (any status), paginated by enrollment_id. Response `Page<Enrollment>`.

**S-10.3.7 `GET /v1/enrollments/{enrollment_id}`** — Auth: ID token (header). The
identity's account must own it, and `expires_ms > now`; else `not_found` (expired
requests vanish, SI-23). Response `Enrollment`.

**S-10.3.8 `DELETE /v1/enrollments/{enrollment_id}`** — Auth: Session, primary-key holder
(else `unauthorized`, SI-36). txn: own account's
enrollment, pending → `declined`; already declined → 204; approved or missing →
`not_found`. Response 204.

**S-10.3.9 `POST /v1/recovery/master-blob`** — Auth: ID token (body). Identity bound to an
active account else `not_found`. Response `{blob, updated_at, account_id}` (`account_id`
additive, SI-47). Effects:
`NOTIFY master_blob_fetched` (ref = account hex) to the account's connections and a mail
to the account email (spec 4.6 / API "notifies every other device").

**S-10.3.10 `PUT /v1/me/master-blob`** — Auth: Session, primary-key holder (else
`unauthorized`). Body `{blob}` 1..=16,384 B. txn: replace, `updated_ms = now`. 204.

**S-10.3.11 `POST /v1/me/reset`** — Auth: ID token (body). Identity bound else
`not_found`. txn: S-9.10.2 Start. Response `{requested_at, effective_at}`. Enforces: 14.2
Reset (7 days, notifies devices and email).

**S-10.3.12 `DELETE /v1/me/reset`** — Auth: Session, primary-key holder (else
`unauthorized`). txn: S-9.10.2 Cancel. 204 (also when none pending).

### S-10.4 Namespaces and usage

**S-10.4.1 `GET /v1/namespaces/{namespace}`** — Auth: Public. Invalid name →
`invalid_request`. Refresh if stale (S-9.12.2). Response `NamespaceInfo`: `manifest` =
parsed manifest JSON as fetched (re-serialized from the stored JSON, unknown members
preserved) or `null` if none usable; `verified`; `trusted`; `metering` (S-9.12.3);
`retention` (S-9.12.4, instance level); `fetched_at` or `null`.

**S-10.4.2 `GET /v1/me/usage`** — Auth: Session. `account: {used: account_used(A),
reserved: acct_reserved[A], quota: quota(A), plan}`; `namespaces`: one row per
`ns_used[A, *]` row (and per namespace of any space A owns), `{namespace, used, quota:
ns_cap or null, metering}`. If the device is not a primary-key holder, rows are limited to
namespaces of spaces listed by `GET /v1/spaces` for this device (API).

**S-10.4.3 `GET /v1/spaces/{space_id}/usage`** — Auth: Session, admin. Response
`{writers: [{account_id, bytes: writer_used[S, W], limit}]}` for every W with a
`writer_used` row or a current person/machine membership, ordered by account_id. Errors:
`not_member`, `not_admin`, `key_not_held`, `not_found`.

### S-10.5 Spaces, keyrings and logs

**S-10.5.1 `POST /v1/spaces`** — Auth: Session. Query `region` optional, must be
`default` else `invalid_request`. Body CBOR `[genesis, epoch0]` (`SpaceCreate`, P-1).
Lock the new space's sequencer; txn: genesis must have no parent (`invalid_request`,
mounted spaces are created through `POST /v1/keyring`); owner == session account (else
`not_admin`); over quota for the owner in that namespace → `quota_exceeded`; then
S-9.3 steps 6-8 for the two entries (genesis + epoch 0, n = 1). Idempotent: same two
entries already stored → 200 with the id. Effects: `space_added` to genesis members other
than the caller's device, namespace fetch kick. Response 200 `{space_id}`. Errors:
`quota_exceeded`, `suite_rejected`, `not_admin`, `stale_keyring`. Enforces: 6.1 space id,
7.3 genesis/epoch rules.

**S-10.5.2 `GET /v1/spaces`** — Auth: Session. Query `namespace` (optional filter),
`after`, `limit`. By default list active spaces where the device holds the membership
key and any machine membership is still current. With `recoverable=true` include
the extra read-only app spaces described in S-8. The response may also
include `account_chain_len`, the length of this account's chain. Clients
use it as a hint to refresh their signed chain before checking for pending
key rotations. It grants no authority. Filter before pagination.
Response `Page<SpaceSummary>`
(S-10.5.3), cursor = space_id hex. A background client may request
`partial=true`. If an authorized space has no log head, return its ID in
the optional top-level `unavailable` array instead of a summary. These
IDs count toward the limit and advance the same cursor, so a page with
empty `items` may still have `next`. Preserve local state for those IDs and
retry separately. Authorization and store errors still fail the request.
The default remains strict for operations requiring a complete inventory.

**S-10.5.3 `GET /v1/spaces/{space_id}`** — Auth: Session or Link, Read. Response
`SpaceSummary{space_id, namespace, owner, parent, role, checkpointer, seq, head,
keyring_n: keyring_len - 1, keyring_hash, oldest_seq, region: "default"}`; for a link,
`role = "reader"`, `checkpointer = false`. Errors: `not_member`, `key_not_held`,
`not_found` (`wrong_region` never in single-node).

**S-10.5.4 `GET /v1/spaces/{space_id}/keyring`** — Auth: Session or Link, Read. Query
`after` (u32, entries `n > after`; absent → from 0). Response `cbor-seq` of raw entries
in order, at most 10,000 (client repeats). Errors as S-10.5.3.

**S-10.5.5 `POST /v1/keyring`** — Auth: Session (role checks per entry inside). Body
`KeyringAppend` (`application/cbor`). Steps: S-9.3. Response 200
`KeyringAppendResponse`. Errors: `not_admin`, `stale_keyring`, `head_conflict`,
`lease_held`, `invalid_request`, `suite_rejected`, `not_found`, `missing_chunk`, and
every S-9.2 code for included batches. Enforces: 7.3 (who may sign, server MUST enforce;
removal + epoch same txn), 7.4 steps 1 and 5, 7.5 step 3 (conditional commit, lease),
7.7, 7.9 (machine registered in signer's chain, role, expiry), 6.1 (mounted namespace),
6.7 (checkpoint), 6.4 (batches).

**S-10.5.6 `GET /v1/spaces/{space_id}/log`** — Auth: Session or Link, Read. Query
`after` (u64, default 0), `limit` (1..=10,000, default 1,000), `wait` (0..=30 s, default
0). Steps: if `after + 1 < oldest_seq` → `seq_truncated` with `oldest_seq`; if `after >
head.seq` → `invalid_request`. Session device: record position `after` (S-9.7.1). Read
`log[S, after+1 ..]` up to `limit` records or 16 MiB of response (at least one record).
If empty and `wait > 0`: subscribe to the space bus first, re-read, then wait until a
`Batches` event or the timeout, and re-read once. Response `cbor-seq` of `LogRecord =
[seq, head, batch]` (batch embedded as its raw canonical bytes, i.e. as a CBOR data
item, not a bstr). Errors: `seq_truncated`, `not_member`, `key_not_held`, `not_found`.

**S-10.5.7 `POST /v1/spaces/{space_id}/log`** — Auth: Session, writer. Body one `Batch`
(`application/cbor`, ≤ 1 MiB). Lock sequencer; txn: S-9.2. Response 200 `{seq, head}`.
Errors: `not_writer`, `not_member`, `key_not_held`, `stale_keyring`, `bad_device_seq`,
`batch_too_large`, `lease_held`, `quota_exceeded`, `missing_chunk`, `suite_rejected`,
`not_found`. Enforces: 6.3 (≤ 1 MiB, atomic), 6.4 steps 1-5, 7.9 expiry, 10.4 step 3,
5.3 edges_hash, 11.4, 8.5 `versions: none`.

**S-10.5.8 `POST /v1/spaces/{space_id}/lease`** — Auth: Session, admin. Lock sequencer;
txn: existing lease with `expires_ms > now` (held by any device, including the caller's:
no renewal, SI-24) → `lease_held` (`retry_after`); else write `lease{lease_id: new l_…,
account, device, expires_ms: now + 5,000}`. Response `{lease_id,
expires_at}`. Errors: `not_admin`, `lease_held`. Enforces: 7.5 (≤ 5 s; other writers'
appends get `lease_held`).

**S-10.5.9 `GET /v1/spaces/{space_id}/checkpoints`** — Auth: Session or Link, Read.
Response `{checkpoints: [unreleased rows by keyring_n asc: {keyring_n, seq, head,
manifest_id, state_hash, signed_at, objections: [{seq, account_id}] by seq asc}],
oldest_seq}`.

**S-10.5.10 `DELETE /v1/spaces/{space_id}`** — Auth: Session; `authorize_space(Owner)`
(non-owner → `not_admin` per API). Lock sequencers of the space and descendants. txn:
S-9.13. Response 202. Errors: `not_admin`, `not_member`, `not_found`.

### S-10.6 Storage

**S-10.6.1 `POST /v1/spaces/{space_id}/reservations`** — Auth: Session, writer. Body
`{bytes}`. txn: S-9.5.2. Response 200 `{reservation_id, bytes, expires_at}`. Errors:
`not_writer`, `quota_exceeded`, `invalid_request`, `rate_limited`. Enforces: 11.2 steps 1-3, 14.5
namespace cap.

**S-10.6.2 `POST /v1/spaces/{space_id}/chunks/have`** — Auth: Session, writer. Body
`{chunk_ids}` (≤ 5,000, Hex). Read txn: `have` = request order, deduplicated, IDs with
`space_chunk[S, C]` present **and** `owner_chunk[O, C]` present and unmarked. Enforces:
10.1 / 11.3 "answer MUST cover only chunks reachable from that space".

**S-10.6.3 `PUT /v1/spaces/{space_id}/chunks`** — Auth: Session, writer; query
`reservation` (required). Content-Type `application/cbor-seq`. Streaming algorithm:
1. Authenticate headers (S-7.3 steps 1-3) **before** reading the body; authorize the space;
   load the reservation: must exist, belong to this space and session account, and be
   unexpired, else `invalid_request`. `budget = bytes - consumed`.
2. Read the body incrementally while feeding every byte to a BLAKE3 body hasher. Parse
   items with a minimal definite-length CBOR head parser: `0x83` (array of 3), bstr of
   length 32 (`chunk_id`), bstr of length 32 (`locality`), bstr head of length `L`.
   Indefinite lengths or other shapes → failure `invalid_request`. `L > 4,326,434` →
   failure `invalid_request`. `running + L > budget` → failure `reservation_exceeded`.
   Stream the L bytes into `<data_dir>/tmp/<random>` while hashing with
   `proto::ChunkIdHasher` (`BLAKE3("fsync chunk id v1" || ciphertext)`, P-8);
   mismatch → failure `bad_chunk_id` (spec 5.2/10.1 MUST). `locality` is accepted and
   ignored (no packs, spec 10.2 MAY skip packing).
3. At the first failure, stop parsing but keep reading and hashing the rest of the body,
   discarding it, up to `budget + 4,326,434 + 1 MiB` total body bytes; beyond that, abort:
   delete temp files and return the failure's code with nothing staged.
4. At end of body, verify the request MAC (S-7.3 step 4) using the streamed body hash;
   failure → delete temp files, `unauthorized`.
5. For file storage, lock each bounded group's stripes and commit cleanup records
   for the distinct files about to be installed. Run `BlobStore::put_after` for the group,
   then stage the successful prefix in request order (S-9.4.3). Remove the matching
   cleanup records in that transaction. If `blob[C]` names a pooled object, the new file
   has no owner: queue it for removal after the 7-day recovery window instead. The first
   failed put or stage ends the prefix. A cleanup error never replaces this result.
6. Response: if at least one chunk staged or no failure: 200 `UploadResponse{staged,
   failed?}`; if nothing staged and a failure occurred: the failure as a Problem with its
   status (API "as the call's status when nothing was staged").
Re-sending an already staged chunk is harmless (no charge, reservation consumed by its
size per spec 11.2 step 4-5 accounting). Enforces: 5.2/10.1 recompute chunk id, 11.2
steps 4-5, 10.1 staging.

**S-10.6.4 `POST /v1/spaces/{space_id}/manifests/{manifest_id}/edges`** — Auth: Session,
writer. Body `EdgesRequest`. txn: S-9.4.2. Response `{state, received}`. Errors:
`missing_chunk`, `invalid_request`. Enforces: 10.4 steps 1-2 (exists, atomic ADD, clear
mark, ≤ 5,000 per txn, edges_hash).

**S-10.6.5 `POST /v1/spaces/{space_id}/chunks/read`** — Auth: Session or Link, Read. Body
`ReadRequest{manifest_id, chunks: [{chunk_id, first_segment?, last_segment?}] (1..=1000),
via?: Hex[] (≤ 64)}`. Read txn: S-9.4.7, plus each chunk's `blob.size`. Segment range:
`fsync_proto::storage::segment_byte_range(size, first_segment, last_segment)` (the
single implementation, with `storage::{SEG = 65_552, HEADER = 2}`; chunker.md C-10.1/C-10.5
re-exports it; test vectors chunker.md C-17.2 `segment_ranges`); `None` →
`invalid_request`. The server does not reimplement the arithmetic. For reference it is:
`nseg = ceil((size - 2) / SEG)`; `first` default 0, `last` default `nseg - 1`; require
`first <= last < nseg`; `start = (first == 0) ? 0 : 2 + first*SEG`,
`end = min(size, 2 + (last+1)*SEG)` — segment 0 includes the 2-byte header, later ranges
do not (SI-26). Response 200 `cbor-seq` of `ChunkRead = [chunk_id, ciphertext-range]` in
request order, streamed (one `get_range` per chunk; no coalescing needed for per-chunk
files). Errors: `not_member`, `key_not_held`, `not_found`. Enforces: 10.3 step 2, 7.9.

### S-10.7 Invitations

**S-10.7.1 `POST /v1/spaces/{space_id}/invites/{invite_id}/send`** — Auth: Session,
admin. Body `{locale?}`. Invite of this space else `not_found`; status cancelled,
accepted or completed → `invite_used`; expired → `invite_expired`; rate limit per invite
(S-7.12). txn: `sent_count += 1`, `last_sent_ms = now`. Effects: mail (S-14) with the link
`{public_url}/invite/{invite_id}`; `NOTIFY invite_received` to accounts in `email_index`.
Response 202. Enforces: 7.4 step 2.

**S-10.7.2 `GET /v1/invites/{invite_id}`** — Auth: Public. Response `InvitePublic{invite_id,
namespace, namespace_name: manifest name if verified else null, inviter_email: inviter
account email, role, expires_at, status}`. Errors: `not_found` (also for invites of
deleted spaces).

**S-10.7.3 `POST /v1/invites/{invite_id}/accept`** — Auth: Session. Body one `Acceptance`
(`application/cbor`). txn:
1. Look up the invitation (`not_found`) and check for a stale acceptance (S-9.9).
   The original account with the invited verified address may retry the same
   signed acceptance after a lost reply. The server verifies the signature
   and compares every signed field. It returns 202 without changing the
   acceptance or sending another notification if the invitation is still
   `accepted` and unexpired, or if it is `completed` and the account is
   still a member. Other requests for a cancelled, accepted or completed
   invitation return `invite_used`. An expired pending invitation returns
   `invite_expired`.
2. `session.email` present and equal (S-9.9) to the invite email → else
   `invite_email_mismatch` (spec 7.4 step 3: "which the server MUST enforce").
3. Decode `Acceptance` canonically; `invite_id`, `space_id` match the invite;
   `account_id == session.account_id`; else `invalid_request`.
4. In the account chain: `device_id` is current and holds `account_key_id` at its current
   generation → else `key_not_held`. Verify `sig` with that device's `DSig`
   (`proto::verify_acceptance`, P-10) → else `unauthorized`. `suite` ≥ space minimum →
   else `suite_rejected`. A `mac` is stored, never checked (admin device checks it).
5. If the account already belongs to this space, return `invalid_request`
   with kind `already_member`. An administrator can change its existing role.
   Otherwise set `status = accepted` and
   `acceptance = {raw, account_id, account_key_id, accepted_ms}`.
Effect: `NOTIFY invite_accepted` (ref = invite_id hex) to every admin/owner account of the
space. Response 202.

**S-10.7.4 `GET /v1/spaces/{space_id}/invites`** — Auth: Session, admin. `Page<InviteAdmin>`
by invite_id; `acceptance.account_created_at` = accepting account's `created_ms`,
`account_reset_at` = its `prior_reset_ms` or `null`, `raw` = B64 of stored acceptance.

**S-10.7.5 `GET /v1/me/invites`** — Auth: Session. Invites in `invite_by_email[session.email
lowercased]` (empty if no verified email), spaces active, `Page<MyInvite>` by invite_id,
all statuses. `confidentiality` is the space's signed profile; the public view omits it.

**S-10.7.6 `GET /invite/{invite_id}`** — Public, `text/html`: a static page showing the
`InvitePublic` fields and "Open this invitation in the application". Not part of the
protocol.

---

## S-11 Realtime channel (API Realtime, spec 12.1-12.2)

### S-11.1 Connection

`GET /v1/realtime` with WebSocket upgrade; Auth: Public at HTTP level (authentication is
in-band). The server selects subprotocol `fsync.v1`; a request not offering it is
rejected with HTTP 400 `invalid_request`. WebTransport is not offered in M1 (SI-21).
Every WebSocket **binary** message carries exactly one `Message = [type: tstr, id: uint,
body]` in canonical CBOR; text messages close the connection (1003). Max inbound message
33,619,968 bytes (the 33,554,432-byte `KeyringAppend` limit of S-9.3 plus 64 KiB for the
`Message` envelope); larger → close 1009. A `KEYRING_APPEND` whose embedded
`KeyringAppend` exceeds any S-9.3 request limit (33,554,432 encoded bytes, 4096 entries,
256 batches) → `REJECT invalid_request`, connection stays open.

### S-11.2 Handshake

1. Within 10 s the client sends `HELLO {session_token, client_nonce}` (any id).
   Anything else, or timeout → close 4400.
2. The server looks the token up (exists, unexpired, account active, device current)
   else sends `REJECT unauthorized` (echoing the id) and closes 4401. If the lookup
   itself fails, it sends that error and closes 1001: the session may be fine. It replies
   `CHALLENGE {server_nonce: 32 random}` echoing HELLO's id.
3. Client sends `PROVE {mac}` (encoding.md E-13.2 `Prove = { mac: h32 }`; unknown keys
   are ignored, E-2.5). `mac == MAC(K_sess, "fsync connect v1", client_nonce ||
   server_nonce)` per crypto.md C-17.4, verified with
   `fsync_crypto::session::SessionKey::verify_connect_mac` (S-18 P-9). No TLS exporter
   in version 1 (SI-27). Bad MAC → `REJECT unauthorized`, close 4401.
4. Server sends `WELCOME {expires: Time of session expiry}` echoing PROVE's id.

Refresh: after WELCOME the client MAY send a new `HELLO` with another session token;
steps 2-4 repeat while the connection keeps working under the old session. The new
session MUST belong to the same account and device, else `REJECT unauthorized` + close
4401. When the current session expires without a refresh, close 4401 ("session
expired"). Messages still queued at that time are not processed. Session deletion (S-10.2.3), device removal, machine revocation and account
reset close affected connections with 4401.

### S-11.3 Message bodies

CDDL of the API, plus these pins:
- `PING`/`PONG` body: `null`. PONG echoes the PING's id.
- `ACK` body: for `APPEND`: `{seq, head}`; for `KEYRING_APPEND` (SI-19):
  `{spaces: [* {space_id: bstr16, keyring_n: uint, keyring_hash: bstr32}],
    batches: [* {space_id: bstr16, seq: uint, head: bstr32}]}`;
  for `SUBSCRIBE` and `UNSUBSCRIBE`: `{}`.
- `REJECT` body: map `{type, title, status, code, ? detail, ...extras}` exactly the
  Problem members (S-7.9), with `space_id: bstr16` added when a subscribe fails for a
  specific space.
- `BATCHES.records`: `LogRecord` items with the batch embedded as a data item.
- Message type strings: `HELLO CHALLENGE PROVE WELCOME SUBSCRIBE UNSUBSCRIBE APPEND
  KEYRING_APPEND BATCHES KEYRING LIVE NOTIFY PING PONG ACK REJECT`. Unknown types →
  `REJECT invalid_request` (connection stays open).

### S-11.4 Client requests

Processed strictly sequentially per connection, in arrival order (replies in order).

- **SUBSCRIBE** `{spaces: [[space_id, seq, keyring_n]]}` (≤ 1,000 spaces per message,
  ≤ 10,000 per connection). All-or-nothing validation for each space: `authorize_space(Read)`;
  `seq + 1 >= oldest_seq` else `seq_truncated` (+`oldest_seq`, `space_id`); `seq <= head.seq`
  and `keyring_n < keyring_len` else `invalid_request` (+`space_id`). On failure: one
  `REJECT` and no subscription changes. Validate the full message before recording any
  positions (S-9.7.1). Open receivers before the final head read and recheck the session,
  membership and head in each write of up to 256 positions. A commit conflict
  reduces the next attempt to a quarter of the page, rounded down with a minimum
  of one space. A busy first space can then use five of the nine normal attempts on its
  own. A lock conflict before the callback finishes keeps the same width.
  On FoundationDB, a confirmed conflict after the position callback completes can
  extend the retry count from 8 to 32 per page. These extra retries use a jittered
  160 ms delay and must start within four seconds of the start of the message.
  All pages share that deadline. The deadline does not cancel a commit in progress.
  A successful full page doubles the next page up to 256.
  If a later page fails, earlier positions are still valid observations. Discard all
  pending receivers. On success, reply `ACK {}` (SI-7, CL-2), install the subscriptions
  and send any
  backlog `KEYRING` (entries `n > keyring_n`, ≤ 1,000 per message) followed by `BATCHES`
  (`seq+1 ..= current`, ≤ 100 records per message), then live pushes. Both use a 2 MiB
  payload target and allow a single larger entry or record. Re-subscribing
  an already subscribed space restarts it from the given position. Semantics of
  `keyring_n`: newest index the client holds (SI-7).
- **UNSUBSCRIBE** `{spaces}`: drop; reply `ACK {}`.
- **APPEND** `Batch`: sequencer + S-9.2 (exactly as `POST .../log`); `ACK {seq, head}` or
  `REJECT`.
- **KEYRING_APPEND** `KeyringAppend`: S-9.3; `ACK` (S-11.3) or `REJECT`.
- **LIVE** `Live`: the connection must be subscribed to `space_id` (else `REJECT
  not_member`); `device_id` must equal the session device (else `REJECT invalid_request`);
  `len(ct) <= 65,536` (else `REJECT invalid_request`); per-space rate limit (excess
  dropped silently). Relay as `LIVE` with id 0 and identical body to every **other**
  connection subscribed to the space; never stored; no reply on success. The server does
  not check `counter`, `seq`, `head` or `mac` (spec 6.6: members only).
- **PING** → `PONG`.

### S-11.5 Server pushes (id 0)

- `KEYRING {space_id, entries}` and `BATCHES {space_id, records}`: within a space, in
  commit order with no gaps (API Rules "Order"). Per connection the server tracks
  `(delivered_n, delivered_seq)` per space; an event starting beyond `delivered + 1` (gap)
  or a bus `Lagged` error triggers a re-read from the store from `delivered + 1`; events
  at or below `delivered` are skipped.
- After pushing a `KEYRING` that removes this connection's account from the space (or
  after the space is deleted), the server stops pushing for that space. When a gap could
  have hidden a membership loss, it closes with 1001 so the client reconnects and
  rechecks membership before resuming. The same applies when access has ended but the
  keyring, read in the same snapshot, is longer than what the connection was sent.
- `NOTIFY {kind, ref}`: kinds and refs exactly the API table; `ref` is lowercase hex for
  IDs, the raw string for `enrollment_id`. Targets:

| kind | sent to connections of |
| --- | --- |
| enrollment_requested | the account |
| invite_received | accounts whose `email_index` matches the invite email (on invite creation and on send) |
| invite_accepted | admin/owner accounts of the space |
| space_added | accounts newly added as person/machine members (incl. genesis) |
| reset_started | the account (reset started or cancelled) |
| master_blob_fetched | the account |
| checkpoint_objection | member accounts of the space |

### S-11.6 Hub

```rust
pub struct Hub { /* Mutex<HashMap<..>> maps; all methods non-blocking except sequencer */ }
impl Hub {
    pub async fn lock_spaces(&self, spaces: &[[u8;16]]) -> SequencerGuard; // sorted, deduped
    pub fn space_bus(&self, s: [u8;16]) -> SpaceReceiver;
    pub fn account_bus(&self, a: [u8;32]) -> AccountReceiver;
    pub fn publish_space(&self, s: [u8;16], event: SpaceEvent);
    pub fn notify(&self, account: [u8;32], event: Notify);
    pub fn register_conn(&self, account: [u8;32], device: [u8;16], session: [u8;32]) -> ConnHandle;
    pub fn kill(&self, sel: KillSelector) -> usize;   // by session | device | account; sends close 4401
}
pub enum SpaceEvent {
    Keyring { first_n: u32, entries: Vec<Bytes> },
    Batches { records: Vec<(u64, [u8;32], Bytes)> },
    LogAdvanced { seq: u64 },                // read the durable records from the log
    KeyringRange { first_n: u32, last_n: u32 },
    Live { from: ConnId, frame: Bytes },      // pre-encoded LIVE message
    Removed { subject: [u8;32] },             // member removal: matching connections stop
    Deleted,
}
```

Each space retains up to 1,024 unread events and 4 MiB of payload across readers.
Each account retains up to 256 notifications and 64 KiB. The hub allocates queues on
demand and removes a topic when its last reader drops. An account notification can
be missed when a reader falls behind. Clients refresh from the API after reconnecting.

A connection checks the socket, subscribed spaces, account notifications, session and
membership. It sends a `PING` every 30 s and closes with 1001 after 90 s of client
inactivity, excluding time spent pushing. Up to 4,096 events and 4 MiB of payload can
wait for a connection. An event can carry only the position of a durable change.
A lagging subscriber resumes from the store. `LIVE` can use only the first half of the
queue capacity and may be dropped.

The socket writer has up to 256 messages and 8 MiB of payload, including the current
send. A single larger message travels alone. The writer allows 30 s plus the message
size divided by 32 KiB/s before giving up. Revoking a session discards queued frames
and attempts to close with 4401. These limits cover payloads and exclude protocol
buffers, socket memory and the client’s incoming request.

---

## S-12 Background workers

### S-12.1 Scheduler

```rust
#[derive(Clone)] pub struct Workers { /* Arc<AppState> */ }
impl Workers {
    pub async fn run_all_once(&self) -> Result<WorkReport, ApiError>; // fixed order below, each to completion
    pub async fn run(&self, w: Worker) -> Result<WorkReport, ApiError>;
    pub fn kick(&self, w: Worker);                                     // wake the periodic loop early
}
pub enum Worker { Reservations, Resets, Purge, Retention, Truncation, PendingManifests,
                  ManifestDrops, StagedChunks, Gc, BlobDeletes, StorageMoves, NativeFiles,
                  SharedReferences, NamespaceRefresh, Housekeeping }
```

With `workers.enabled`, each worker has its own interval and uses the configured
clock. The scheduler starts a pass immediately. It spreads subsequent passes
across the hour to avoid starting several database transactions together.
The timer for each regular sweep uses the interval in the table below.
After a delay, it runs once for overdue work and skips missed ticks up to
the next scheduled time. A kick can wake the worker early. Neither event
moves the regular schedule. Passes may still overlap. Native file scans
use the separate loop described below.

Shared object installations elect one maintenance process. `run_all_once`
follows enum order, attempts later workers after failures and reports the failure.
Each worker checks current state during a transaction before applying a due item.
Skip unreadable records for this pass and report them. Retain the records for repair.

Time-ordered hints use `due[queue, at, row]`. Backfill existing expiry records in
pages of 512. Housekeeping checks the backfill cursor and first hint for sessions,
pending sessions, enrollments and leases in one read transaction. It skips a
queue only after backfill is complete and no hint is due. If that read fails,
it checks each queue separately. Consuming a pending session removes its
expiry hint in the same transaction. A stale hint cannot expire a renewed
session or lease.

Recurring retention and truncation work has at most one current slot per space and queue
at `due[0, queue, row]`. The scheduling transaction also updates the matching
hint. `due[0, queue]` holds resumable discovery progress. Initial discovery and
weekly audits use pages of up to 2,048 rows or 16 MiB (allow one oversized
row). Process scheduled spaces in groups of up to four concurrently. Back off a
failed evaluation from one minute up to six hours. Stop the pass after 32
consecutive failures.

`NativeFiles` has no turns. Its loop fills free slots on every tick, kick and
finished pass. A slot belongs to the blocking thread, so it outlives the loop
and a lost coordination session. See
[when Sync checks a tree](../../space-storage.md#when-sync-checks-a-tree).

| Worker | Interval | Work (all times via Clock) |
| --- | --- | --- |
| Reservations | 60 s | `reservation_expiry` rows `<= now`: release `bytes - consumed`, delete (spec 11.2, 24 h) |
| Resets | 60 s | S-9.10.2 effective and +30 d steps |
| Purge | 1 h | S-9.13 for spaces with `deleted_ms + 30 d <= now` |
| Retention | 1 h | S-9.6.4 for due spaces and policy changes |
| Truncation | 1 h | S-9.7.2 and S-9.7.3 for due spaces |
| PendingManifests | 1 h | `mstate_pending` rows with `created_ms + 7 d <= now`, `live == false`, `chunk_ref[O,M] == 0` → `manifest_drop` (spec 10.4 "pending manifest not made live within 7 days is removed and its edges rolled back") |
| ManifestDrops | kicked + 10 s | S-9.4.5 |
| StagedChunks | 1 h | `owner_chunk_staged` rows with `staged_ms + 7 d <= now`: if `chunk_ref == 0`, unmarked, no `mstate[O,C]`: delete the owner row (uncharge), see "owner row deletion" (spec 10.1 "deleted after 7 days") |
| Gc | 1 h | `owner_chunk_del` rows with `del_ms + 30 d <= now`: if still `chunk_ref == 0` and marked: owner row deletion (spec 10.4 "MUST NOT be physically deleted until 30 days later") |
| BlobDeletes | kicked + 60 s | Files use `blob_delete[C]` under a stripe lock and recheck `blob[C]` is absent. One sweep per pass, because uploads in progress also have rows. Shared storage fences `object_reap` generations, confirms each deletion and reschedules failures. |
| StorageMoves | kicked + 15 s | Resume pending storage moves and clean up old copies. |
| NativeFiles | kicked + 5 s | Fill available slots for native file scans. |
| SharedReferences | 5 s | Expire cursors and resume cleanup for shared objects when enabled. |
| NamespaceRefresh | 1 h | S-9.12.2 |
| Housekeeping | 5 min | expired `session`, `pending_session` (> 60 s), `enrollment` (expired + 1 d), `idem` (> 24 h), `lease` rows; rate-limit buckets idle > 1 h |

### S-12.2 Owner row deletion

One txn, under the stripe lock: delete `owner_chunk[O,C]`,
`chunk_owner`, index rows, `space_chunk[*,C]`/`chunk_space[C,*]` for spaces owned by O;
uncharge if it was counted; `blob[C].owners -= 1`; at 0 delete `blob[C]` and insert
`blob_delete[C]`; kick BlobDeletes.

A file can also have a `blob_delete` entry during an upload. It is eligible for
deletion only when `blob[C]` is absent under the stripe and metadata locks. Before
unlinking, rewrite the entry and await its durable commit. Keep the stripe until
the filesystem operation finishes and cleanup is acknowledged. Referenced chunks
retain their owner rows.

If `blob[C]` names a pooled object, the file may be the source of a recent move.
The worker sets `expired` when a window ends. It deletes the file only when
this flag is set and no later move protects the file. If a failed upload left
a cleanup entry for a pooled chunk without a known deadline or this flag,
start a new seven-day recovery window and remove the entry.

A move from a local file to a pool also records the deadline under
`storage/recover-file/1/<chunk>` in the host table. An older deadline for
the same path cannot clear a later one. Each cleanup checks for this
record before deleting, even if a purge already removed the blob row.
The worker that processes the matching deadline removes the record
and requests deletion in one transaction.

---

## S-13 OIDC

### S-13.1 Bundled dev issuer (spec 14.2 "The single-node profile bundles a minimal issuer")

Enabled by `oidc.dev_issuer = true` (default true). Issuer URL `I = public_url + "/oidc"`.
Signing key: P-256, persisted as PKCS#8 DER at `<data_dir>/oidc-es256.der` (generated on
first start); `kid = hex(BLAKE3(SEC1 uncompressed public key))[0..16]`.

| Endpoint | Behaviour |
| --- | --- |
| `GET /oidc/.well-known/openid-configuration` | `{issuer: I, authorization_endpoint: I+"/authorize", token_endpoint: I+"/token", jwks_uri: I+"/jwks", response_types_supported: ["code"], subject_types_supported: ["public"], id_token_signing_alg_values_supported: ["ES256"], code_challenge_methods_supported: ["S256"], scopes_supported: ["openid","email","profile"], grant_types_supported: ["authorization_code"], token_endpoint_auth_methods_supported: ["none"], claims_supported: ["iss","sub","aud","exp","iat","nonce","email","email_verified"]}` |
| `GET /oidc/jwks` | `{keys: [{kty:"EC", crv:"P-256", x, y, kid, alg:"ES256", use:"sig"}]}` (x, y = B64 of the 32-byte coordinates) |
| `GET /oidc/authorize` | Query `response_type=code`, `client_id`, `redirect_uri`, `scope` (must contain `openid`), `state`, `nonce?`, `code_challenge`, `code_challenge_method=S256` (required; PKCE). Invalid → 400 text. Renders an HTML form with one email field and the parameters as hidden inputs (no password: dev only). |
| `POST /oidc/authorize` | Form fields as above + `email`. Creates a 32-byte random code, stores `{client_id, redirect_uri, code_challenge, nonce, email_lc, sub, expires: now+60 s}` in memory; 302 to `redirect_uri?code=<B64>&state=<state>` (`&` if the URI already has a query). |
| `POST /oidc/token` | `application/x-www-form-urlencoded`: `grant_type=authorization_code`, `code`, `redirect_uri`, `client_id`, `code_verifier`. Code single-use, unexpired, same client and redirect URI, `B64(SHA-256(code_verifier)) == code_challenge`; else 400 `{"error":"invalid_grant"}`. Response `{access_token: B64(32 random), token_type: "Bearer", expires_in: 3600, id_token, scope: "openid email"}`. |
| `POST /oidc/test/token` | Only when `oidc.dev_test_endpoints = true` (default false; `TestServer` sets it). JSON `{email, client_id?: default "fsync-test", email_verified?: default true, ttl_secs?: default 3600}` → `{id_token}`. |

ID token: JWS ES256 with header `{alg:"ES256", typ:"JWT", kid}` and claims `{iss: I, sub,
aud: client_id, exp: now+3600 (s), iat: now, nonce? , email, email_verified}` where
`sub = "u_" + hex(BLAKE3(email_lc))[0..24]` (stable per email). Any `client_id` and any
`redirect_uri` are accepted (dev issuer; SHOULD NOT be exposed publicly — logged warning
when `public_url` is not loopback). Times from `Clock` (so tests can expire tokens).

### S-13.2 Configured issuers

```toml
[[oidc.issuers]]
issuer = "https://accounts.example.com"   # exact `iss` string
audiences = ["client-a", "client-b"]      # optional; absent = any `aud`
```

### S-13.3 ID token verification

```rust
pub trait IdTokenVerifier: Send + Sync + 'static {
    fn verify<'a>(&'a self, token: &'a str, now: Ms) -> BoxFut<'a, Result<VerifiedIdentity, IdTokenError>>;
}
pub struct JwksVerifier; // configured issuers + in-process dev issuer
```

1. Decode the header (`jsonwebtoken::decode_header`); `alg` ∈ {ES256, ES384, RS256, PS256,
   EdDSA}; read `iss` from the unverified payload only to select the issuer; it must be a
   configured issuer or the dev issuer, else `unauthorized`.
2. Key: dev issuer → in-process public key. Other issuers → JWKS from discovery
   (`{iss}/.well-known/openid-configuration` → `jwks_uri`), cached 1 h; an unknown `kid`
   triggers one refetch, at most once per 60 s per issuer. `fsync_issuer_keys::KeyCache`
   implements this for the standalone server and for Drive's native applications, whose
   sets are cached for 5 min:
   - A fetch fails if the issuer cannot be reached, answers with an HTTP error, or sends
     metadata that is invalid or names another issuer. It is not repeated for 10 s.
   - Until a fetch succeeds, cached keys stay in use up to 6 h after they were fetched.
     Steps 3 and 4 still apply in full. The next successful fetch replaces the whole set.
   - A token without a usable key is `unavailable` until a fetch succeeds, then
     `unauthorized` if the issuer's current set does not have its key.
   - A fetch runs in its own task and is shared by all callers. It records its result even
     if the request that started it is cancelled. A token whose key is cached waits for it
     at most 1 s.
3. `jsonwebtoken::decode` with `Validation`: algorithm from step 1, `iss` exact,
   `aud` ∈ `audiences` when configured (else `validate_aud = false`), `exp` checked against
   `Clock` (disable the library's own time check and compare `exp*1000 + 60,000 > now`,
   `iat*1000 <= now + 60,000`).
4. `sub` non-empty. `email` used only if `email_verified` is JSON `true` (or the string
   `"true"`).
5. The instance never accepts ID tokens as session credentials (spec 14.2); they are only
   inputs to the ID-token-level calls.

---

## S-14 Email

```rust
pub struct Email { pub to: String, pub subject: String, pub text: String }
pub trait Mailer: Send + Sync + 'static { fn send(&self, m: Email) -> BoxFut<'_, Result<(), MailError>>; }
pub struct LogMailer;            // tracing::info!, default
pub struct DirMailer(PathBuf);   // writes <dir>/<ms>-<random>.eml (RFC 5322, text/plain UTF-8)
pub struct MemoryMailer;         // tests: Mutex<Vec<Email>>; fn take(&self) -> Vec<Email>
```

Sent after commit, best effort (failure logged, never fails the call). Messages:
invitation (`subject: "<inviter email> invited you to <namespace name or namespace>"`,
body contains the link on its own line), reset started (contains `effective_at`), reset
cancelled, master blob fetched. SMTP is out of scope for M1.

---

## S-15 Configuration, discovery, binary

### S-15.1 Config file (TOML)

```toml
listen = "127.0.0.1:8080"
public_url = "http://127.0.0.1:8080"    # discovery `api`; signed into sessions; no trailing slash
data_dir = "./data"
shutdown_timeout_secs = 40               # drain deadline after SIGTERM or Ctrl-C

[session]
ttl_secs = 3600                          # SI-1
id_token_max_age_days = 30

[oidc]
dev_issuer = true
dev_test_endpoints = false
# [[oidc.issuers]] issuer = "...", audiences = [...]

[metering]
enabled = true
# [[metering.keys]] key_id = "op-2026", suite = 1, public_key = "<B64 composite public key>"

[plans]
default = "standard"
[[plans.plan]]
name = "standard"
quota = "100GiB"
# retention = { versions = [{ keep = "all", for_days = 30 }], trash_days = 30 }
# namespace_quota = { "org.example.drive" = "10GiB" }

# [retention]   instance override, same shape as Retention

[mail]
kind = "log"            # "log" | "dir"
# dir = "./data/outbox"

[rate_limit]
enabled = true
trust_forwarded_for = false
per_account_rps = 50
per_account_burst = 200
per_ip_rps = 10
per_ip_burst = 50

[metrics]
# Both must be set to enable the independent monitoring listener.
# listen = "127.0.0.1:9091"
# token_file = "/run/secrets/sync-metrics"

[workers]
enabled = true

[truncation]
enabled = true
```

`Config` is `serde::Deserialize` with `#[serde(deny_unknown_fields)]` and defaults equal
to the values shown. Environment overrides (applied after the file): `FSYNC_LISTEN`,
`FSYNC_PUBLIC_URL`, `FSYNC_DATA_DIR`, `FSYNC_LOG` (tracing env-filter,
default `info`), `FSYNC_SHUTDOWN_TIMEOUT_SECS` ([shutdown](../../replicas.md#stop-a-server),
at most 3600). Config path: `--config <path>` or `FSYNC_CONFIG`; absent → all
defaults. The [metrics listener](../../monitoring.md) also accepts `FSYNC_METRICS_LISTEN`
and `FSYNC_METRICS_TOKEN_FILE`. Validation at start: `public_url` parses as http(s) URL without query/fragment
and is stored without trailing `/`; plan quotas parse (S-9.12.2 grammar); metering keys
decode.

### S-15.2 Constants (not configurable)

Mirror spec 15.1 / API: max batch 1,048,576; max chunk ciphertext 4,326,434; manifest
4,194,304; edge slice 5,000; reservation 24 h and 1 GiB per writer per space; staged and
pending lifetime 7 d; GC grace 30 d; checkpoint window 7 d; device activity 90 d; lease
5 s; pending session 60 s; request skew 60 s; long-poll 30 s; idempotency 24 h; reset
delay 7 d; space purge 30 d; manifest cache 24 h; over-quota allowance 1 MiB/space/day,
small-op threshold 4,096 B; enrollment lifetime 15 min.

### S-15.3 Startup

Create `data_dir`, `tmp/` (emptied), `blobs/`; open SQLite and create tables; load or
create the dev issuer key; build deps; spawn workers when enabled.

`serve` handles SIGTERM and Ctrl-C before any of these steps, since the first process of a
container has no default action for them. A signal abandons the startup like a crash would,
so every step MUST be safe to repeat. One-shot commands keep the default action, so that an
interrupted command never reports success.

### S-15.4 Binary

```
fsync-server serve [--config PATH]
fsync-server metering-key generate --key-id ID --out FILE      # composite keypair (crypto C-6); prints public B64
fsync-server grant sign --key FILE --namespace NS --metering none|account
                            [--quota 50GiB] --expires YYYY-MM-DD [--trusted]   # prints Grant JSON
```

---

## S-16 Testing hooks (`feature = "testing"`)

```rust
pub struct TestOptions { pub initial_offset_ms: i64 /* default 0 */,
                         pub rate_limits: bool /* default false */,
                         pub truncation: bool /* default true */,
                         pub start_workers: bool /* default false */, pub config: Option<Config> }
pub struct TestServer {
    pub url: String,                     // http://127.0.0.1:<ephemeral>, == discovery `api`
    pub clock: Arc<OffsetClock>,         // S-2.1; clients share clock.offset_handle()
    pub mailer: Arc<MemoryMailer>,
    pub manifests: Arc<StaticManifestFetcher>,
    pub workers: Workers,                // periodic runs only with start_workers, otherwise call run_all_once()
    pub data_dir: tempfile-like guard,
}
impl TestServer {
    pub async fn start(opts: TestOptions) -> TestServer;
    pub fn origin(&self) -> &str;                                          // == url
    pub fn issue_id_token(&self, email: &str) -> String;                   // client_id "fsync-test"
    pub fn mint_id_token(&self, email: &str, client_id: &str) -> String;   // dev issuer, Clock-based
    pub async fn run_maintenance_once(&self);                              // = workers.run_all_once()
    pub async fn set_account_quota(&self, account: [u8;32], bytes: u64);   // per-account plan override
    pub async fn set_namespace_policy(&self, ns: &str, manifest_json: &str); // installs a fetched,
                                                                           // verified manifest now
    pub async fn blob_count(&self) -> u64;                                 // physical blobs
    pub async fn shutdown(self);
}
```

These names are normative for client.md C-20.1 / C-23.5 item 8 (which use
`TestServer::start(TestOptions)` and `set_namespace_policy(ns, manifest_json)`). The
client's `TestClock` is built from `server.clock.offset_handle()`, so `TestClock::advance`
and `server.clock.advance` move the same offset; HTTP `Date` (S-7.3.1), request-MAC skew
(S-7.3) and all expiry rules then agree. `set_account_quota` writes an
`AccountRow.quota_override: Option<u64>` (`#[serde(default)]`) that `quota(O)` (S-9.5.1)
prefers over the plan. `set_namespace_policy` signs grants with a test metering key that
`TestServer` configures (crypto C-6), when the JSON contains a `grant` member with
`"sig": "auto"`.

Every Clock-dependent rule MUST have a test that advances `clock` and calls
`workers.run_all_once()` (e.g. reservation expiry, staged expiry at 7 d, GC at 30 d,
pending manifest expiry, retention phases, truncation window, reset at 7 d, lease 5 s,
pending session 60 s, request skew). Test names cite the spec section (architecture.md).

### S-16.1 In-process commit entry point (prolly-tree.md PT-13 S5, PT-11.6 W3)

```rust
pub struct Ack { pub seq: u64, pub head: [u8; 32] }
/// Locks `space`'s sequencer (S-2.3), then runs S-9.2 (`commit_batch`, expected keyring
/// length = current) in one `run_write`, then publishes effects; exactly the code path of
/// `POST /v1/spaces/{id}/log` minus HTTP parsing and the request MAC. The principal is a
/// synthetic `SessionCtx` for (`session_account`, `device`): no session row is needed, but
/// the device must be current in the account chain and the account a writer of the space.
pub async fn commit_batch(server: &Server, session_account: [u8; 32], device: [u8; 16],
                          batch_bytes: &[u8]) -> Result<Ack, ApiError>;
```

The benchmark builds `server` with `Server::new(cfg, ServerDeps::from_config(&cfg).await?)`
where `cfg.data_dir` is the directory it chooses, so the `MetaStore` is `SqliteStore` and
the `BlobStore` is `FsBlobStore` in that directory (S-1.3, S-5, S-6.2). Feature `testing`
only.

---

## S-17 Spec issues (ambiguities, contradictions, gaps) and resolutions

Each item: what the spec/API says → what the server does → why.

- **SI-1 Session lifetime.** 14.2 and the API Sessions page say 1 hour; 15.1 says 24
  hours. → 1 hour (`session.ttl_secs = 3600`, configurable). Two of three sources, and
  the shorter lifetime is the conservative choice; refresh is cheap (two calls).
- **SI-2 Discovery path.** 14.1 renders as `/.well-known/fsync`.json (misplaced
  backtick); the API says `GET /.well-known/fsync.json`. → Serve
  `/.well-known/fsync.json`, alias `/.well-known/fsync`.
- **SI-3 Dangling cross-references.** 12.3/12.4 cite "section 8 / sections 4 and 6 of API
  reference"; the API has no numbered sections. → Read as the Storage, Accounts and Spaces
  pages. No behavioural impact.
- **SI-4 Suite identifiers.** 4.1 says every stored structure carries a suite and
  `suite_rejected` applies to "structure uses a suite below the space's minimum", but
  `KeyringEntry` (7.3) and `Batch` (6.3) have no `suite` field; `OpEnvelope`,
  `ChainEntry`, `Acceptance` do. → encoding.md adds `suite` to `KeyringEntry` (E-6.1) and
  `Batch` (E-10.1). The server checks `OpEnvelope.suite`, `Batch.suite`,
  `KeyringEntry.suite`, `ChainEntry.suite`, `Acceptance.suite` ≥ the minimum
  (`suite_rejected`), and the suite-equality rule (E-2.8, L1): a structure's `suite` equals
  the suite byte of every signature, public key, KEM ciphertext and wrap inside it
  (`invalid_request`; S-9.2.1 B6, S-9.3.1 K2). A genesis minimum suite the instance does
  not support is `suite_rejected`.
- **SI-5 Keyring length vs index.** Batch `keyring_len` is a length (6.3, 6.4 step 2:
  "equals the keyring's current length"); `SpaceSummary.keyring_n` is the newest index;
  the Problem member `keyring_n` is documented as "the current keyring length"; 6.5 step 3
  checks the role "at keyring entry `keyring_len`", which is one past the last entry. →
  `keyring_len` = number of entries (newest index + 1); the role check uses the state after
  applying entries `0..keyring_len-1`; Problem `keyring_n` carries the length (as documented,
  despite the name); `SpaceSummary.keyring_n` and KeyringAppend response `keyring_n` carry
  the newest index.
- **SI-6 Batches inside a KeyringAppend.** Unspecified which keyring length they must be
  signed against. → The length after all of the request's entries for that space (entries
  apply first, then batches): a promoted child's re-issued version batches are necessarily
  signed against the new keyring. Rewrap batches after a history break (client.md C-14.1)
  are not sent inside the KeyringAppend; they are ordinary log appends after it commits
  (S-9.3 request limits).
- **SI-7 SUBSCRIBE positions.** `keyring_n` cannot express "no entries yet" (genesis is
  n = 0), and the API gives no success reply. → `keyring_n` = newest index the client holds
  (a client with nothing fetches the keyring over HTTP first, which it must do anyway to
  verify the space id); entries `n > keyring_n` are sent. On success the server replies
  `ACK {}` before the backlog, so clients can tell success from a pending `REJECT`.
- **SI-8 Write links.** 7.6 has write links with signing keys; the API lets links call only
  read calls, and a `Batch` needs an `account_id` and a device in an account chain. → M1
  links are read-only; a `member` add of a link with role writer is stored but the link
  cannot append.
- **SI-9 Creating machine accounts.** 4.2/7.9 define machine accounts with their own
  chain, but no call creates one (`POST /v1/accounts` needs an ID token and master blob). →
  `POST /v1/accounts` accepts `{kind: "machine", entry}` with Session auth by a
  primary-key holder of the owner, after the owner's chain registers the machine id
  (`AccountCreateRequest` machine form, encoding.md E-16.3, P-11).
- **SI-10 Promotion ownership and edge registration.** 7.5 step 2 registers S′'s edges
  before S′ exists (the edges call needs an existing space), and nothing says who owns
  S′. → The owner of a mounted space MUST equal the parent's owner (so billing, quota and
  direct manifest references stay with the root owner, and 10.4's "same owner" rule holds);
  the admin registers pending edges (pages and `CheckpointRoot`) through the parent space's
  path; because manifest state is per owner (SI-11), S′ can reference them at commit. The
  content itself is referenced in S′ by re-issued `version` ops in S′ batches of the same
  request (S-9.3.3); without them S′ reads of file content would be `not_found` and the
  content would be lost once the parent's superseded versions age out.
- **SI-11 Per-owner storage state.** 10.6 keys manifest state and chunk refcounts
  globally with one "owner account", while 10.4 restricts direct references to the same
  owner and 7.8 moves across spaces (possibly across owners) re-issue versions with "the
  same manifests"; a global state row cannot be re-registered by a second owner. →
  `mstate`, `medge`, `chunk_ref` and `owner_chunk` are keyed by owner; bytes are stored once
  (`blob`), but each owner pays for the chunks referenced in its spaces ("counted once per
  chunk ID" per owner; no cross-account dedup, consistent with 1.3). A different owner
  must upload (dedup is physical only) and register edges itself.
- **SI-12 References other than version ops.** 10.3 authorizes reads only for manifests
  "referenced by a retained op", but checkpoint roots are referenced by keyring entries,
  and Prolly pages, sub-manifests and document snapshots are reached through other
  manifests, never by an op. → Checkpoint entries count as references until released
  (S-9.7.3); a chunk is readable through a path of edges from a referenced manifest, which
  the client supplies as the additive `via` member of `ReadRequest`; GC cascades through
  nested manifests; a pending manifest that is an edge of another manifest does not
  expire while referenced. Manifest references in `snapshot`/`view` ops are kept until the
  space is purged (no retention rule exists for them in 8.5).
- **SI-13 ID token on every session.** The Sessions page says a person's device includes
  an ID token, but 14.2/Notes say the instance MAY require a fresh one at most every 30
  days. → `id_token` is optional for persons; required when the device's last verified ID
  token for this account is older than 30 days (`signin_required`).
- **SI-14 Edge checks at commit.** 5.3 says the server checks the edge list against
  `edges_hash`; 10.4 step 2 compares with the hash given at registration. → Both: at the
  last slice against the registered hash, and at commit the op's `edges_hash` must equal
  the registered one (`invalid_request`); an incomplete or absent registration is
  `missing_chunk` (API).
- **SI-15 Streaming upload vs request MAC.** The MAC covers the body hash, known only at
  the end of a streamed `PUT .../chunks`, while chunks are "recomputed as they arrive". →
  Chunks are verified and spooled to temp files while streaming, nothing is committed
  before the MAC is verified at the end, the rest of the body is drained (bounded) after a
  failure so the MAC can still be checked.
- **SI-16 Append idempotency.** The API says appending a batch is idempotent by content,
  but 6.4 step 3 would reject a re-sent batch with `bad_device_seq`. → A byte-identical
  re-send of an already committed `(device, device_seq)` returns the original `{seq, head}`
  (`devbatch` index, kept while the batch is retained).
- **SI-17 Retention details.** "Then one per day for 1 year, then one per month" and
  `VersionRule.for_days` do not say whether durations are cumulative; 11.4's "version
  removals" names no op kind. → Rules are consecutive phases (ages `[start, start +
  for_days)`), daily/monthly keep the newest per UTC day/month; only `tombstone` and
  `objection` ops, plus the 256-byte `tree` delete of a node tombstoned in the same batch,
  are free when over quota (S-9.5.4).
- **SI-18 Grant signing input.** API Status: undefined. → encoding.md E-14.6 defines it
  (covers key id, namespace, metering, quota, expiry and the `trusted` flag, which the API
  `Grant` type has but 14.5 omits); the server verifies per S-9.12.3.
- **SI-19 ACK bodies.** `Ack = {? seq, ? head}` cannot carry a `KeyringAppend` result. →
  Extended map S-11.3 (additive); `SUBSCRIBE` and `UNSUBSCRIBE` are answered with `ACK {}`
  (the API lists no reply for `UNSUBSCRIBE`; an empty ACK is harmless and lets clients
  correlate).
- **SI-20 Log bytes.** 11.1 counts "log bytes in FDB"; profiles must be indistinguishable
  (3.2). → All profiles count batch and keyring bytes toward the owner's namespace usage
  and the writer's usage; truncation releases batch bytes.
- **SI-21 Realtime URL and transport.** The discovery example gives an `https://` URL; the
  API allows WebTransport or WebSocket. → M1 serves WebSocket only; clients map
  `http(s)` → `ws(s)`.
- **SI-22 `GET /v1/me` for machines.** `Me` requires issuer, subject and email strings. →
  Empty strings for machines; additive `Me.kind: "person"|"machine"` and
  `Me.owner: Option<Hex32>` (encoding.md E-16.3, P-11).
- **SI-23 Enrollment expiry.** `Enrollment.status` has no `expired`. → Expired
  enrollments are `not_found` on poll and omitted from lists; lifetime 15 minutes.
- **SI-24 Lease renewal.** Unspecified. → A device that already holds a live lease gets
  `lease_held` like anyone else (no renewal, so a lease is always ≤ 5 s and other writers
  are never starved); after expiry any admin device may take a new one.
- **SI-25 Truncation positions.** 6.7 records "the highest seq each member device has
  presented"; the Realtime page says the `SUBSCRIBE` position is what is recorded. → The
  max of `SUBSCRIBE` positions, `GET .../log` `after` values and committed `seen_seq`, per
  device of a current member, with the time of the last presentation for the 90-day rule.
- **SI-26 Segment ranges.** The read call selects 64 KiB segments but does not say whether
  the 2-byte chunk header is returned. → Returned only when the range starts at segment 0.
- **SI-27 TLS exporter.** 12.1 adds the TLS exporter to `PROVE` "where the platform
  exposes it"; browsers cannot, and the API's `Prove` omits it. → Not used in version 1
  (crypto.md C-17.4): `Prove = {mac}`, the MAC covers only the context and both nonces;
  any other key in `PROVE` (e.g. a legacy `channel_binding`) is ignored.
- **SI-28 Device removal rotation.** 4.2 "Removing a device MUST rotate every account key
  it held" cannot be checked by the server: chain appends are one entry per call. →
  Client responsibility; server enforces only the per-entry signer rules.
- **SI-29 Invite identity and cancel.** `GET /v1/invites/{id}` has no space in the path,
  so invite IDs must be unique instance-wide; the cancel entry's shape is unspecified. →
  Duplicate invite IDs are `invalid_request`; the body shape is encoding.md's (P-3).
- **SI-30 Commit rules beyond 6.4.** 6.4 lists five steps; the API adds `lease_held`,
  `quota_exceeded`, `missing_chunk`, `batch_too_large`. → S-9.2 merges them in a fixed
  order; additionally the server checks every op's epoch is the current one (4.4 "New
  writes MUST use the newest epoch") and `seen_seq <= seq`.
- **SI-31 Owner and inherited members.** 7.2 "Owner cannot be removed"; 7.5 inherited
  admins "cannot be removed there". → Removal/role change of the owner, and direct
  removal/role change of an inherited member, are `invalid_request`.
- **SI-32 Promotion checkpoint.** 7.5 step 3 creates S′ with a checkpoint before S′ has a
  log. → A checkpoint at `seq = 0` with a zero head is valid. Its tree carries structure,
  names and metadata only (no heads); the heads arrive as re-issued `version` ops in S′
  batches of the same request (S-9.3.3).
- **SI-33 Quota and keyring.** 11.4 covers ops only. → Keyring entries are never rejected
  for quota (revocation must always work); `POST /v1/spaces` checks over-quota (API lists
  `quota_exceeded`).
- **SI-34 Reset aftermath.** "The old account's spaces are deleted 30 days later." → At
  `effective + 30 d` they are marked deleted like `DELETE /v1/spaces` and purged 30 days
  after that (an operator restore window, consistent with the DELETE semantics).
- **SI-35 Manifest fetching scope.** 14.4 says the instance fetches manifests; nothing
  bounds which. → Only namespaces that have a space on the instance; at most 24 h cache;
  failures retried hourly.
- **SI-36 Primary-key-holder failures.** No error code is given for "Session,
  primary-key holder" calls when the device is not one. → `unauthorized`.
- **SI-37 Space deletion by a non-owner.** Owner-only call whose API error is
  `not_admin`. → `not_admin` as documented.
- **SI-38 Server errors.** The Errors page has no 5xx code. → `internal` (500) and
  `unavailable` (503, `Retry-After`).
- **SI-39 Self-enrollment pairs.** "A self-enrollment (`enroll-device` ... together with
  its `add-key`)" but the call appends one entry. → Two calls; the `add-key` is accepted
  with the ID token when it immediately follows that device's self-enrollment.
- **SI-40 Adding people without an invite.** 7.4 says people join only by invitation but
  no server MUST requires an invite behind a `member` add. → Not required (admins are
  trusted to follow 7.4; inherited copies have no invite); the server only marks a matching
  accepted invite `completed`.
- **SI-41 Account-key minimum chain length.** 7.3 asks clients to reject batches from
  devices not current at the stated chain length. → The server's check is stronger: the
  device must be current now (6.4 step 1).
- **SI-42 Batch signer vs session.** Unspecified whether a session may relay another
  account's batch. → `batch.account_id` and each keyring entry's `account_id` must equal the
  session account (keeps quota, lease, machine-expiry and rate-limit attribution exact).
- **SI-43 LIVE fan-out.** The message table says "relayed to subscribed members"; the
  Realtime page says "the space's other subscribers". → Not echoed to the sending
  connection.
- **SI-44 "Over quota".** Not defined whether "at" the limit is over. → `used >= limit`.
- **SI-45 Usage of unmetered namespaces.** 14.5: does not count against the account
  quota; the manifest `quota` still caps it. → `account.used` excludes them; `ns_used` and
  the namespace cap apply.

- **SI-46 Keyring entry anchors.** 7.3 gives every entry `(log_seq, log_head)` "the
  signer had verified" but no server rule; 6.5 step 4 needs to know which entries were
  anchored before a batch. → The server accepts an entry only when its anchor is the
  space's current head (`head_conflict` otherwise), so anchoring order equals commit order
  (agreed with client.md C-23.5 item 1).
- **SI-47 Bootstrapping without a session.** Recovery and self-enrollment need the account
  id and the chain before a session exists; the API returns neither. → Additive
  `account_id: Hex32` in `EnrollmentCreateResponse`, `Enrollment`, `MasterBlob` (always
  serialized by the server; encoding.md E-16.3, P-11) and in the `invalid_request` Problem
  of `POST /v1/accounts` for a bound identity; `GET .../chain`
  also accepts an ID token (own account) and Link auth (client.md C-23.5 items 4, 5, 9).
- **SI-48 Batched edge registration.** prolly-tree.md PT-4.3 would like edges of many
  manifests in one request; the API registers one manifest per call. → Not added in M1
  (one manifest per call, ≤ 5,000 edges); revisit with measurements (spec 16 "Tree at
  scale").
- **SI-49 `seen_head` check (beyond the critic's checklist).** The consistency round asked
  for "exactly" the S-9.2.1/S-9.3.1 rules, but client.md C-9.2 step 6 treats a batch whose
  `seen_head` differs from the retained log head at `seen_seq` as tampering (`SeenHead`),
  and encoding.md E-18.4 asks the server to check it. → S-9.2 step 10 always checks
  `seen_head` (`invalid_request`) against the head-only index `log_head[S, seq]` (table 65,
  32 B per batch, written at commit, kept through truncation, deleted at purge), so a wrong
  `seen_head` for a truncated `seen_seq` is rejected too; a client that verified from
  genesis checks every `seen_seq`. Otherwise one buggy writer could wedge the space for every
  client, the same failure the checklist exists to prevent. (Consistency round 3: the
  earlier "only while retained" rule left that hole.)
- **SI-50 `versions: none` inside a promotion.** With `versions: none`, S-9.2 step 12
  removes superseded records at once; a parent `moved` op committed before an S′ batch in
  the same request could drop `manifest_space[O, M, P]` and make the S′ re-issue fail
  `missing_chunk`. → Pruning is deferred to the end of the `KeyringAppend` (still one
  transaction), so batch order does not matter (S-9.3.3).
- **SI-51 Manifest size.** The API makes a manifest above `max_manifest_bytes` (4 MiB)
  `invalid_request`, but `PUT .../chunks` only knows `max_chunk_bytes`. → Checked when the
  manifest's edge list is finalized (S-9.4.2 step 6). Non-container chunk shapes (e.g.
  prolly-tree.md's `CheckpointRoot`) are accepted; uploads are never rejected by container
  shape, only by `max_chunk_bytes` (chunker.md C-8.7, S-1).
- **SI-52 Access without history leaks mounted descendants.** 4.4 gives a member added
  without history no earlier epochs, but a carried-forward mount key lets them unwrap every
  earlier `ParentWrap` of every mounted descendant. → (consistency round 2) The epoch
  after a history-less add has a new mount pair (K4/K9); each descendant D gets its
  inherited add immediately followed by a history-break epoch of D whose `HistoryBridge`
  carries a `parent_wrap` (bridge key under `BridgeKeyToParentMount` to the parent's
  previous mount key), which is how D's inherited pre-break members recover; the server
  enforces presence and adjacency (S-9.3.2) and L1 shape (K1, K2, K7).
- **SI-53 Descendant break epochs rotate the mount key too.** The round-2 resolution
  lists D's break epoch as "new SEK, DK carried forward, `parent_wrap`, `HistoryBridge`"
  without naming `mount_public`, while its rule (1) requires a non-null `mount_public` in
  any epoch following a `MemberAdd` without history. D's inherited add is such an add, and
  if D's mount seed were carried forward the new member could unwrap every earlier
  `ParentWrap` of D's own descendants (the same leak one level down). → (consistency round
  3) Resolved by the single-space rule of encoding.md E-6.4 / E-2.9 item 5, enforced by
  `KeyringState::apply` for server and client alike: every epoch entry whose `history` is a
  `HistoryBridge`, and every epoch entry that ends a removal run, has a non-null
  `mount_public` (K4). The server keeps the cross-space presence/adjacency check of
  S-9.3.2.
- **SI-54 Empty bridge wrap lists.** Under K6 (round 2) `HistoryBridge.wraps` covers only
  non-inherited members with `first_epoch < epoch`, which is empty for a break epoch of a
  space whose pre-break members are all inherited (e.g. a promoted S′ when the parent adds
  someone without history). encoding.md E-6.3 still declares `HistoryBridge.wraps:
  [+ MemberWrap]`. → The server treats it as `[* MemberWrap]` (K1, P-13), by the same
  reasoning the critic applied to `EpochBody.wraps`; emptiness is governed only by K6.
  Flagged for encoding.md; an E-19 vector for an empty-wraps bridge is wanted.
- **SI-55 Directness of removals.** `MemberRemove` has no `inherited` flag, so S-9.3.2
  could not classify removals. → Derived from the removed member's current record
  (`Applied::MemberRemove.before.inherited`); `MemberChange` keeps the record's flag (K8);
  propagation into D applies only where the subject's record in D is inherited (S-9.3.2).
- **SI-56 Parent mount key for children-only admins.** 7.5 lets a member of S′ alone rotate
  S′, but `ParentWrap` named only a key id. → `ParentWrap.mount_public` (encoding.md E-6.3);
  the server checks it only at L1 (K1, K2). Whether it equals the parent's current mount
  key at the entry's anchor is client L2 (client.md C-8.2), not a server rule.
- **SI-57 KeyringAppend size.** The API gives no request limit; prolly-tree.md and
  client.md allowed 256 batches of 1 MiB while the server accepted 32 MiB. → (consistency
  round 3) Three normative limits in S-9.3: ≤ 33,554,432 bytes of encoded `KeyringAppend`,
  1..=4096 entries, 0..=256 batches; clients pre-check both size limits (`TxTooLarge`).
- **SI-58 Links and mounts.** 7.4 step 5 propagates "membership" to mounted descendants and
  7.5 copies "the parent's members", but the API says a link reads "its one space", and
  `link_token` maps a bearer to one space. → (round 3) Links are never inherited (K11,
  S-9.3.2): propagation and promotion genesis cover person and machine members only; link
  clients do not follow mounts in M1. A link add reusing a `bearer_hash` already present
  is `invalid_request`, so a bearer can never be silently re-pointed at another space.
- **SI-59 Account-key references.** Spec 7.3 gives `MemberRecord.{key_id, key_gen,
  chain_len}` and `AccountKeyBody` but no server check against the subject's chain, while a
  client faults the space (`KeyringRule`) when `chain_len` exceeds the chain. → (round 3)
  K10, enforced at commit with the subject's current `AccountState`; wraps always target the
  chain's public key, never `AccountKeyBody.public`.
- **SI-60 Mounted genesis membership.** 7.5 step 1 ("the parent's members copied as
  inherited") had no enforcement; an omitted member decrypts S′ but gets `not_member`. →
  (round 3) S-9.3.1 genesis with parent requires the exact copy of P's person and machine
  records (`invalid_request`).
- **SI-61 History-less adds without invites.** 4.4/7.4 tie "without history" to the
  invitation, but direct adds exist (SI-40, machines, links). → (round 3) Classified by
  `wraps` alone (K9, encoding.md E-6.4).
- **SI-62 Free deletes when over quota.** A client delete is a `tombstone` plus a `tree`
  delete in one batch (prolly-tree.md PT-7.4), which the old "every op is a tombstone" rule
  charged to the allowance, contradicting 11.4. → (round 3) The paired 256-byte tree delete
  is free too (S-9.5.4).

---

## S-18 Dependencies on other areas

Function names are the server's expectations; owners may rename, but the semantics must
exist. "Proposal" items are defined here because the server is the verifier; the owning
file may override, in which case this file must be updated.

### fsync-proto / encoding.md

- **P-1 Strict decoding.** `X::decode_canonical(&[u8]) -> Result<X>` for `ChainEntry`,
  `KeyringEntry`, `Batch`, `OpEnvelope`, `Acceptance`, `SpaceCreate`, `KeyringAppend`
  (returning each embedded entry/batch with its canonical bytes), realtime `Message` and
  bodies. MUST reject non-deterministic encodings (RFC 8949 4.2), trailing bytes,
  indefinite lengths. Encoders for `LogRecord`, `Batches`, `Keyring`, `Ack`, `Reject`,
  `Challenge`, `Welcome`, `Notify`.
- **P-2 Account chain = encoding.md E-21 `chain::AccountState`.** The one incremental,
  cloneable, snapshot-encodable state machine shared with the client (E-21 names and
  signatures win over the ones here). The server needs: genesis from entry 0 (returning
  the derived `account_id`); `apply(entry_bytes)` (n, prev, suite, suite equality,
  composite signature by the signer device or the master key, who-may-sign per the API
  table, `device_id`/`key_id` recomputation of E-4) returning an `Applied` summary;
  queries at the current length: `len`, `head_hash`, `device(id) -> Option<{dkem_public,
  dsig_public, current}>`, `holds_key(device, key_id)` (current generation),
  `key_exists(key_id)`, `primary_key_id`, `is_primary_holder(device)`,
  `machine_registered(account_id)` (registered ∧ not revoked), `enrolled_by(n) ->
  Option<device>`; errors distinguishing Unauthorized / Malformed / Suite; snapshot
  encode/decode (S-8).
- **P-3 Keyring = encoding.md E-21 `keyring::KeyringState`.** Shared with the client.
  `apply(entry_bytes, device_valid callback)` enforcing every L1 rule, the 7.3
  who-may-sign, and the server-checkable E-6.4 L2 rules (S-9.3.1 K1-K9), returning an
  `Applied` summary (E-21.2 names win) from which the server needs, per kind: genesis
  {space_id, namespace, owner, min_suite, parent, members[]}, invite {Create{invite_id,
  email, role, with_history, expiry, has secret} | Cancel{invite_id}}, member
  `MemberAdd{record, invite_id}` / `MemberRemove{before}` / `MemberChange{before, after}`
  (record: role, checkpointer, key_id, key_gen, first_epoch, inherited, expires,
  byte_limit, bearer_hash?; directness of a removal = `before.inherited`, S-9.3.2), epoch
  {epoch, recipients = wrap member set, history_break, mount_rotated}, account-key
  {member, key_id, key_gen, chain_len},
  policy, checkpoint {seq, head, manifest_id, edges_hash, state_hash}. Queries (at the
  current length; the client also uses prefix-length queries): `len`, `head_hash`,
  `owner`, `namespace`, `min_suite`, `parent`, `epoch`, `mount_key`, `member(subject)`,
  `role_of(account)`, `is_checkpointer(account)`, invites, policy. Errors: NotAdmin,
  Stale, Suite, Unauthorized (sig/device), Malformed (incl. L2 list rules).
- **P-4 Batch = encoding.md E-21.3 `log::verify_batch_static`.** `(bytes, space,
  min_suite, key: FnOnce(&AccountId, &DeviceId, u32) -> Result<SigPublicKey, BatchError>)
  -> Result<Batch, BatchError>` (E-21.3's signature wins): canonical decoding, Merkle root,
  every L1 rule of S-9.2.1 (padding, `plain`, `version_id`, suite equality, suite ≥
  `min_suite`), composite signature over `ctx("fsync batch v1") || cbor(batch \ {ops,
  sig})` with the key `key` returns. The server's `key` answers from the session
  account's current chain (S-9.2 step 6); then `KeyringState::check_batch_author`. Keyring
  length and epoch come from P-3 queries in S-9.2. (Replaces the former
  `verify_batch_for_commit` proposal.)
- **P-5 Plain fields = encoding.md E-21 `plain::server_view`.** `(&OpEnvelope) ->
  Result<PlainInfo>`:
  `kind`; for `version`: `version_id`, `parents`, `manifest_id`, `edges_hash`; for
  `tombstone`/`moved`: `version_id`, `parents` (a `moved` op's destination space is inside
  `ct`, encoding.md E-17 #21, E-21.4; the server never needs it);
  `objection`: `checkpoint_n: u32` (assumed: the objection names the checkpoint by its
  keyring index); `other_manifest_refs: Vec<[u8;32]>` for `snapshot`/`view`/others. Server
  needs exactly these (spec 6.2 "plain MUST contain only fields the server needs").
- **P-6 Subject ids.** Every keyring member subject (account, machine, link) is a 32-byte
  id (accounts: account_id; links: a 32-byte link id). Link member bodies carry the bearer
  token hash.
- **P-7 Hashes.** `log_head(prev: &[u8;32], batch_bytes) -> [u8;32]` per encoding.md
  E-10.4 (`H(ctx("fsync log head v1") || prev || batch_id(batch))`; spec 6.4 writes
  `BLAKE3(batch)`, encoding.md pins it as `batch_id`), `HEAD_0 = [0;32]`, first batch seq 1; `keyring_entry_hash(bytes)` (used for `prev`, `keyring_hash`);
  `chain_entry_hash(bytes)`; `space_id(genesis_bytes)` = first 16 B of
  `BLAKE3("fsync space id v1" || bytes)`; `account_id(entry0_bytes)`.
  Assumes first `device_seq` of a device in a space is 1.
- **P-8 Storage hashes.** `ChunkIdHasher` (incremental `BLAKE3("fsync chunk id v1" ||
  ciphertext)`); `edges_hash(&[[u8;32]])` = `BLAKE3("fsync edges v1" || id_0 || id_1
  || ...)` (edge list = concatenated raw 32-byte IDs, assumption).
- **P-9 Auth inputs.** crypto.md C-17.1 (session signature), C-17.3 (request MAC) and
  C-17.4 (connect MAC, `Prove = {mac}`) are normative byte for byte; encoding.md E-14.3/
  E-14.4 refer to them. The implementations live in `fsync_crypto::session`
  (`verify_session`, `SessionKey::verify_request_mac`, `SessionKey::verify_connect_mac`,
  `body_hash`/`BodyHasher`); proto's `auth::*` functions only forward to them, and the
  server calls those. `auth::grant_sig_input(..)` (E-14.6) stays in proto.
- **P-10 Acceptance.** `verify_acceptance(&Acceptance, dsig_public) -> bool` over the
  context `fsync invite acceptance v1` and `cbor(acceptance \ {sig})` (encoding.md
  E-11.2, crypto.md `ACCEPTANCE_SIG`).
- **P-11 Types.** `ErrorCode` including `ErrorCode::{Internal, Unavailable}` (S-7.9,
  SI-38), `Problem` including `account_id: Option<AccountId>` (SI-47) and `space_id:
  Option<SpaceId>` (`REJECT`, S-11.3), and the serde JSON request/response types of the API
  (encoding.md E-16.3 `api`, E-15) with these additive members, by exactly these names:
  `EnrollmentCreateResponse.account_id: Hex32`, `Enrollment.account_id: Hex32`,
  `MasterBlob.account_id: Hex32` (always serialized by the server; `Option` with
  `#[serde(default)]` when decoding; SI-47); `ReadRequest.via: Option<Vec<Hex32>>` (≤ 64,
  omitted when absent; S-9.4.7); `Me.kind: "person"|"machine"`, `Me.owner: Option<Hex32>`
  (SI-22); `AccountCreateRequest` as an untagged enum of the person form `{id_token, entry,
  master_blob}` and the machine form `{kind: "machine", entry}` (SI-9; the `kind` member is
  a one-value enum so the person form never matches a machine body and vice versa).
- **P-12 Storage ranges.** `storage::segment_byte_range(container_len: u64, first:
  Option<u32>, last: Option<u32>) -> Option<Range<u64>>` and `storage::{SEG = 65_552,
  HEADER = 2}` (chunker.md C-10.5; S-10.6.5).
- **P-13 Keyring bodies for mount history.** `ParentWrap = {wrapped, mount_public,
  mount_key_id}` with L1 `mount_key_id = ids::mount_key_id(mount_public)` and suite
  equality on `mount_public`; `HistoryBridge = {box, type, wraps: [* MemberWrap],
  parent_wrap: ParentWrap / null}` (bridge key wrapped with `BridgeKeyToParentMount`, crypto
  C-12.2 0x06, to the parent's previous mount key); `EpochBody.wraps: [* MemberWrap]`;
  `inherited = true` ⇒ `first_epoch = 0` (L1, E-6.2); `KeyringState::apply` enforces K4-K9
  (K4's single-space rule: non-null `mount_public` in every `HistoryBridge` epoch and every
  epoch ending a removal run; K9's classification of a direct `MemberAdd` by `wraps` alone,
  E-6.4) and `pending_epoch()` is true after a history-less add as after a removal run
  (E-21.2; S-9.3 step 8). Proposed for `apply` as well: K11 (no inherited link).
- **P-14 Account-key reference rule (encoding.md E-6.2/E-6.4).** One pinned rule, which the
  server checks at commit (K10) with the subject's current `AccountState`: (`key_id`,
  `key_gen`) a generation present in the subject's chain at prefix `chain_len`; `chain_len
  <= ` the chain's length; `AccountKeyBody.public` equal to the chain's public key for
  (`key_id`, `key_gen`). Uses `AccountState::key(k).generations` (`generation`,
  `introduced_n`, `public`) and `generation_at`; a proto helper encoding.md names for it
  wins over this description.
- **P-15 Mounted genesis copy (encoding.md E-6.4).** `GenesisBody.members` of a mounted
  space = exactly the parent's current person and machine records, `inherited = true`,
  `first_epoch = 0`, other fields unchanged (S-9.3.1). The server reads P's
  `KeyringState::members_at(P.len())` within the request.

### fsync-crypto / crypto.md

- **C-1** `kem::KemPublicKey::from_bytes(dkem_public)?.encapsulate() ->
  Result<(KemCiphertext, KemSharedSecret), CryptoError>` (crypto.md C-26; hybrid P-384 +
  ML-KEM-768).
- **C-2** `sig::SigPublicKey::from_bytes(public)?.verify(ctx, parts: &[&[u8]], &Signature)
  -> Result<(), CryptoError>` with `sig::Signature::from_bytes(sig_bytes)?` (crypto.md
  C-26; composite ECDSA P-384 + ML-DSA-65). The suite of a signature is its first byte
  (`Signature::as_bytes()[0]` after `Signature::from_bytes`), compared with the structure's
  `suite` by proto's suite-equality rule; there is no `suite_of` function.
- **C-3** `hash::mac(key: &[u8;32], ctx, parts) -> [u8;32]` and `hash::kdf(key: &[u8;32],
  ctx, info: &[&[u8]]) -> Zeroizing<[u8;32]>` (crypto.md C-26, C-2.2/C-2.3; key first,
  then context, then input).
- **C-4** Context constants used (through crypto/proto functions only; the server never
  spells them): session v1, session key v1, request v1, connect v1, manifest grant v1, link
  bearer hash v1, chunk id v1, edges v1, log head v1, space id v1, account id v1, keyring
  v1, batch v1, (invite) acceptance v1.
- **C-5** Session key per crypto.md C-17.2: `KDF(ss, "fsync session key v1",
  account_id || device_id || client_nonce || server_nonce)`; exposed as
  `session_key(ss, account_id, device_id, client_nonce, server_nonce) -> [u8;32]`.
- **C-6** Composite keypair generation and signing (for the metering-key CLI and tests),
  public-key byte encoding used in `MeteringKey.public_key`.
- **C-7** Key parsers to validate `dkem_public`/`dsig_public` in enrollments.
- **C-8** `bearer_hash(bearer: &[u8;32]) -> [u8;32]` (crypto.md C-19:
  `H(LINK_BEARER_HASH, bearer)`, context `fsync link bearer hash v1`), equal to the
  `bearer_hash` stored in link member bodies (encoding.md `LinkKeys.bearer_hash`).
- **C-9** `device_id` is derived per encoding.md E-4 (crypto.md C-0.3/C-4.3 corrected to
  match); the server uses `proto::ids::device_id(dsig_public, dkem_public)` in
  S-10.3.5 and through `AccountState` for chain entries.
- **C-10** `fsync_crypto::session` (C-17) is the only implementation of the session
  signature, request MAC and connect MAC (P-9).

### chunker.md

- **K-1** Chunk ciphertext = 1 B version || 1 B suite || STREAM segments of 64 KiB
  plaintext + 16 B tag (65,552 B), last segment shorter; `max_chunk_bytes = 4,326,434`.
  Manifests are chunks and obey the same maximum, plus `max_manifest_bytes` at finalize
  (S-9.4.2 step 6). Non-container chunks exist (prolly-tree.md `CheckpointRoot`); the
  server MUST NOT reject uploads by container shape, only by `max_chunk_bytes`; segment
  ranges are applied only when a read request gives segment bounds (chunker.md C-8.7,
  S-1, C-10.1 as corrected by the consistency round). The range arithmetic is
  `fsync_proto::storage::segment_byte_range(container_len, first, last) ->
  Option<Range<u64>>` with `storage::{SEG, HEADER}` (chunker.md C-10.5; the chunk crate
  re-exports it); the server calls it and has no copy of its own.

### prolly-tree.md

- **T-1** As prolly-tree.md PT-4.3 states: every page with edges is a manifest registered
  through the edges call (children before parents), the `CheckpointRoot` is a manifest whose
  edges are `[root page]` and is the checkpoint entry's `manifest_id`, and reads name the
  parent page as `manifest_id`. The server supports exactly that through the upward search
  of S-9.4.7 (and the optional `via`), serves a manifest's own chunk, and cascades GC through
  nested manifests (S-9.4.5). Not provided: multi-manifest edge registration (SI-48).
- **T-2** PT-13 S5 / PT-11.6 W3: provided as `testing::commit_batch` (S-16.1).
- **T-3** PT-8.7 promotion: the seq-0 checkpoint tree holds X as ROOT plus X's live (not
  deleted) descendants only, with no heads; the heads are re-issued `version` ops in S′
  batches of the promotion request (S-9.3.3). S′'s entries are exactly `[genesis, epoch 0,
  checkpoint]` (no `member` entries) and S′ batches use `keyring_len = 3`; PT-8.7 step 1
  and PT-13 S7 follow client.md C-14.2. PT-13 E5 builds `CheckpointBody` with
  `edges_hash` (checked in S-9.3.1 `checkpoint`).

### client.md

client.md C-23.5 items 1-12 are adopted: 1 → S-9.3 step 6.2b (SI-46); 2 → S-9.3 steps 6/9;
3 → S-9.2 step 3; 4, 5, 9 → SI-47; 6 → S-9.3.1 genesis with parent; 7 → S-9.4.7 and
S-9.4.6 (`snapshot` refs); 8 → S-16; 10 → S-9.4.3 (sum of ciphertext lengths); 11 → SI-7;
12 → S-11.5. Further expectations on the client:

- **CL-1** Request MAC, session signature and connect MAC through the shared P-9
  functions (crypto.md C-17); `FSync-Timestamp` in decimal unix seconds; `PROVE` is
  `{mac}`.
- **CL-2** `SUBSCRIBE` is answered with `ACK {}` before backlog; `KEYRING_APPEND` ACK body
  per S-11.3; `keyring_n` semantics SI-7.
- **CL-3** MAY use `via` for nested manifest reads (else the server searches upward);
  registers promotion edges (pages and `CheckpointRoot`) through `/v1/spaces/{parent}/...`
  before the commit (SI-10); a mounted space's genesis owner MUST equal the parent's owner
  (SI-10). Promotion request shape per S-9.3.3 (client.md C-14.2): entries exactly
  `[genesis, epoch 0, checkpoint]`; `GenesisBody.members` = exactly P's person and machine
  members (links stay on P), each `inherited = true`, `first_epoch = 0` (not copied from
  the parent), all other fields copied (S-9.3.1); epoch 0 `wraps = []` plus `parent_wrap`;
  checkpoint with `edges_hash` and a tree of X plus its live descendants, no heads; S′
  batches re-issuing every head; mount/moved/delete ops over one or more parent batches
  (`moved.parents` may be empty); whole request ≤ 33,554,432 encoded bytes and ≤ 256
  batches, pre-checked (`TxTooLarge`).
- **CL-9** Device ids are derived (encoding.md E-4), not random; a mismatching
  `device_id` in an enrollment or chain entry is `invalid_request`.
- **CL-10** E2E harness uses `TestServer::start(TestOptions)`, `TestServer.clock:
  Arc<OffsetClock>` (client `TestClock` shares `offset_handle()`) and
  `set_namespace_policy(ns, manifest_json)` (S-16).
- **CL-11** An L1 failure in a served batch or entry is tampering (`NonCanonical`/
  `KeyringRule`), never `FaultyOp`; the server rejects all of them (S-9.2.1, S-9.3.1). A
  served op with `op.epoch` other than the newest epoch at prefix `keyring_len` is tamper
  (`TamperCheck::EpochAtKeyring`, checked in C-9.2 before ops apply); S-9.2 step 7 rejects
  such batches.
- **CL-12** Adding a member without history to a space with mounted descendants (client.md
  C-14.1): the space's epoch after the add has a non-null `mount_public`; in the same
  request each descendant D gets its inherited `MemberAdd` (`first_epoch = 0`) immediately
  followed by a history-break epoch of D (new SEK, DK carried forward, new mount pair,
  `parent_wrap` to the parent's new mount key, `HistoryBridge` with `parent_wrap` to the
  parent's previous mount key); rewrap ops and a post-break checkpoint follow in every
  such D (S-9.3.2), as ordinary log appends after the KeyringAppend commits (S-9.3).
  Links are not propagated (SI-58).
- **CL-13** (round 3) client.md C-8.2 checks as client L2 (`KeyringRule`): K10 when it
  fetches the subject chain (C-6.7 or for wrapping), wrapping only to the chain's public key;
  the mounted-genesis copy rule (S-9.3.1) when it can read the parent's keyring; K9's
  `wraps`-only classification and K4's single-space mount rule through `apply`.
- **CL-14** (round 3) `delete()` emits the `tombstone` and its 256-byte `tree` delete with
  the same `node_tag` in one batch and nothing else (client.md C-10.5), which S-9.5.4 treats
  as free when over quota; client.md E-22 asserts a delete commits after the daily
  allowance is spent.
- **CL-15** (round 3) Clients read the `Date` response header (exposed by CORS, S-7.8) for
  skew correction.
- **CL-16** (round 3, disagreement flagged for the next critic round) client.md C-22 (the
  `ParentWrap` freshness note near SI-33) relies on "the server rule that every parent mount
  rotation re-keys all descendants in the same request". server.md has no such general rule:
  it enforces descendant entries only through propagation of person/machine changes
  (S-9.3.2: an inherited removal in D forces D's epoch by K4; a history-less add forces D's
  break epoch). A parent rotation with no propagated change (link removal, SI-58; a plain
  `epoch` with a new `mount_public`) is not required to re-key descendants. Either client.md
  drops that sentence (freshness then rests on its own C-8.2 "not older than the previous
  `ParentWrap`" check), or the next round adds a server rule "a non-null `mount_public` in T
  requires an epoch entry in every D ∈ desc(T) later in the request"; this file did not add
  it because the round-3 resolution said "as today".
- **CL-8** Keyring entries are anchored at the current head (SI-46); on `head_conflict`
  re-read the log, re-anchor, re-sign.
- **CL-4** Re-sends a batch unchanged after a lost ACK (idempotent, SI-16); keeps one
  `device_seq` sequence per (device, space) starting at 1.
- **CL-5** Sends `id_token` on `POST /v1/sessions` at least every 30 days; handles
  `signin_required`.
- **CL-6** One reservation covers one completed upload. The client can retry an
  interrupted `PUT` with the same reservation. A failed upload can stage a prefix.
- **CL-7** Creates [machine accounts](../machines.md) through the owner’s
  session with `POST /v1/accounts {kind: "machine", entry}` after appending
  the registration to the owner's chain (SI-9). The service proves its
  own device key in later sessions. Registration grants no space access.

## Implementation note server-store-1 (storage layer: S-4.1 `str` terminator)

S-4.1 terminated `str` components with a single `0x00`. That encoding is not prefix-free:
`str("a")` = `61 00` is a prefix of `str("a\0")` = `61 00 FF 00`, so a prefix scan for one
string (e.g. `invite_by_email[email_lc, *]`) also returns rows of another string that
extends it with NUL, and a following fixed-width component that starts with `0xFF`
(`email_index`, `invite_by_email`) cannot be decoded unambiguously. Implemented: `0x00`
inside the string is still escaped as `0x00 0xFF`; the terminator is **`0x00 0x00`**. The
encoding is prefix-free and byte order still equals component-wise order (`""` < `"\0"` <
`"a"` < `"a\0"` < `"aa"`). `KeyReader::str` rejects `0x00` followed by anything other than
`0x00`/`0xFF`, unterminated strings and invalid UTF-8 as `Corrupt`. Pinned by
`testvectors/server-store.json` (`str "a\u0000b"` = `6100ff620000`).

## Implementation note server-store-2 (storage layer: details S-3/S-5 left open)

- **Scan limits.** A `limit` outside `1..=10_000` is `StoreError::Backend` (a bug; no new
  variant).
- **Failed operations poison the transaction.** If any `ReadTx`/`WriteTx` call inside a
  transaction returns an error and the closure still returns `Ok`, the backend does not
  commit and returns that error. A closure therefore cannot commit a transaction in which a
  statement did not apply.
- **Conflict wins.** If any operation inside a transaction returned `Conflict`,
  `MetaStore::read`/`write` return `Conflict` (and never commit) whatever the closure
  returned, so a closure that turned it into a domain error (`?` into `ApiError`, then
  `Aborted` in the S-3.3 adapter) is still retried by `run_write`. `run_read`/`run_write`
  also enforce this themselves (they observe every operation's result), so a backend that
  forgets it is still correct. `run_read` does not retry; it returns `Conflict`. This
  matters for backends whose serialization failures surface on statements (PostgreSQL
  SQLSTATE 40001, S-5.6).
- **Scan statements bind the limit** (`... ORDER BY k ASC LIMIT ?n`, S-5.4), so the
  prepared-statement cache holds one statement per table, bound shape and direction.
- **`add` overflow.** `add` reads the counter first (same transaction, single writer) and
  fails with `Backend` if `current + delta` overflows `i64`; the S-5.4 upsert + `n = 0`
  delete follow unchanged. `delta = 0` is a no-op.
- **Read transactions end with `ROLLBACK`** (not `COMMIT`): equivalent for a read-only
  snapshot and cannot fail with `SQLITE_BUSY`. Reader connections also run
  `PRAGMA query_only = ON`.
- **Retry budgets.** `SqliteStore::write` can re-run a transaction that hit
  `SQLITE_BUSY`/`SQLITE_LOCKED` up to `SqliteOptions::write_retries` times with the S-3.3
  jittered backoff before returning `Conflict`. The default is **0**: each attempt already
  waits up to `busy_timeout` (10 s) and `run_write` applies the S-3.3 budget (8 retries),
  so a store-level budget would multiply the two while the caller holds the S-2.3
  sequencer mutexes. `SqliteOptions { busy_timeout_ms: 10_000, readers: 4, write_retries:
  0 }` is the default; tests lower the busy timeout.
- **Crash safety of the connection.** A panic inside a closure rolls the transaction back
  (drop guard) and returns a borrowed reader to the pool; the writer mutex is used through
  poisoning. A transaction found open at the start of `write`/`read` is rolled back first.
- **Typed access.** `store::tables::<table>` (one module per S-4.4 table) exposes `T`
  (`MapTable<Row>` CBOR rows, `RawTable` raw protocol bytes for `chain` and
  `keyring_state`, `FixedTable<32>` for `medge`, `CounterTable`), `key(..)`, `prefix1(..)`,
  `Key` and `decode_key(..)`. `VersionRow.parents` is a CBOR array of 32-byte byte strings.
  CBOR values with trailing bytes are `Corrupt`.
- **Wire time and ids (S-2.2)** are hand-written in `ids.rs` (no `time` crate): `format_time`
  clamps to 1970..=9999; `parse_time` follows encoding.md E-15.3 (fraction truncated to
  seconds, leap second `60` rejected).
- **Config (S-15.1).** `log_filter` (`FSYNC_LOG`, default `info`) is environment-only
  (`#[serde(skip)]`); `mail.dir` defaults to `<data_dir>/outbox`; validation additionally
  rejects duplicate plan names, an undefined `plans.default`, invalid namespace keys in
  `namespace_quota` (S-9.12.1), a `for_days`-less version rule that is not last, empty
  `versions` lists, non-http(s) or duplicate OIDC issuers, empty `audiences`, duplicate
  metering `key_id`s, `suite != 1`, rate limits of 0 when enabled. Metering public keys
  must be strict B64 of a suite-1 `SigPublicKey` layout (crypto.md C-4.1): 2050 bytes, byte
  0 = `0x01`, byte 1953 = `0x04` (uncompressed P-384 point). The full parse (point on the
  curve) happens where the key is first used (`nsmanifest`, via `fsync-crypto`).
  `public_url` authority must be `host[:port]` with host a non-empty `[A-Za-z0-9.-]` name
  (no leading `.`/`-`, no `..`) or `[IPv6]` that parses as `Ipv6Addr`; port is 1-5 digits
  fitting `u16`.
- **Startup helper.** `fsync_server::open_storage(&Config)` performs the storage part of
  S-15.3 (create `data_dir`, empty `tmp/`, open `meta.sqlite3` and `blobs/`).
- **Chunk stripe locks (S-2.3)** are `blob::ChunkLocks` (`lock`, `lock_many` in ascending
  stripe order).
- **Fan-out directory durability (S-6.2).** Before the first object is installed under
  `<root>/xx` or `<root>/xx/yy` in a process, `FsBlobStore` creates the directory if needed
  and fsyncs its parent (also when it already existed, since a concurrent creator may not
  have synced yet), then remembers it in a per-store bitmap. The leaf directory is still
  synced after every rename and on duplicate uploads, including retries after
  a failed directory sync. This relies on Unix directory sync and the storage
  system honoring flushes. PostgreSQL volume markers are also flushed before
  pairing and after activation.
- **Session secrets in rows.** `PendingSessionRow.shared_secret` and
  `SessionRow.session_key` are `tables::SecretKey32`: encoded exactly like a `serde_bytes`
  `[u8; 32]` (CBOR byte string, format unchanged), `Debug` prints `<redacted>`, zeroized
  on drop; `expose()` returns the bytes.
- **Binary.** `src/main.rs` exists as the S-1.2 `fsync-server` binary placeholder: it
  prints that the binary is not wired yet and exits with status 2. The component that
  builds `Server` (S-1.3) and S-15.3/S-15.4 replaces it.

## Implementation note server-core-1 (HTTP core, auth, accounts: details left open)

- **Module layout (S-1.2).** Added `state.rs` (`AppState` = `Arc<AppInner>`, the router
  state, plus `Effect` and `AppState::apply_effects`, S-2.3), `domain/usage.rs` (the
  S-9.5.1 accessors `quota_of`, `metered`, `ns_cap`, `account_used`, `over_quota`, and the
  two usage calls; `domain/quota.rs` keeps S-9.5.2-S-9.5.4), and `workers/` (`mod.rs`:
  scheduler, `Resets`, `Housekeeping`, `NamespaceRefresh`; `storage.rs`: `run(state, w)`
  for every other worker, owned by the storage component). Pages owned by later
  components (`http/{spaces,keyring,log,invites,realtime,storage}.rs`) expose
  `routes() -> Router<AppState>` already merged by `http::router`.
- **Auth extractor.** `auth::Authed` authenticates whatever level the headers claim
  (Session S-7.3, Link S-7.4, `FSync-Id-Token`, Public) and buffers the body; the MAC
  is verified before the handler runs. Route body limits are a request extension
  `auth::BodyLimit` (`.route_layer(Extension(BodyLimit::new(n)))`, `BodyLimit::batch()`
  for `batch_too_large`; default 1 MiB `invalid_request`). Streaming uploads use
  `auth::authenticate_session_headers` (steps 1-3, 5) and `PendingSession::finish(hash)`
  (step 4).
- **Rate-limit keys (S-7.12).** A middleware charges the per-IP bucket (`p:<ip>`) for every
  request without a `FSync`/`FSync-Link` credential; Session calls charge `a:<hex>`
  after authentication (a failed session authentication charges the IP bucket); Link
  calls charge `l:<token hash>` with the per-IP rates. Buckets read the server `Clock`.
- **Idempotency (S-7.10).** The middleware authenticates the request itself (full MAC check
  for sessions, link lookup, ID token from the header or the JSON `id_token` member) before
  looking up `idem`, so a stored response is never replayed to a caller that could not have
  made the request. It refuses a bad session or link credential itself; a request without a
  valid ID token passes through unstored.
- **ID-token appends and genesis errors.** `POST /v1/accounts`: every genesis failure
  except an unsupported suite (`suite_rejected`) is `invalid_request`, including a bad
  entry-0 signature (S-10.3.1). `POST /v1/accounts/{id}/chain` for an unknown account is
  `not_found` before the authorization step.
- **Sessions.** A person's `POST /v1/sessions` with a verified-email ID token also updates
  `account.email`/`email_verified` and `email_index` (S-9.11 step 2). A reset that takes
  effect also deletes the account's `email_index` row (invitations no longer notify it).
- **Dev issuer.** `Server::new` loads (or creates) the dev issuer key itself (the S-1.3
  `ServerDeps` has no slot for it); `ServerDeps::from_config` loads the same file for the
  `JwksVerifier`. Authorization codes live in memory. ID-token `email` claim = the email as
  typed, `sub` from its lowercase form.
- **Namespaces.** `GET /v1/namespaces/{ns}` returns the stored manifest JSON with unknown
  members preserved but invalid known members dropped (the same per-member sanitizing as
  S-9.12.2), so typed clients can parse it. A 404/410 fetch is a successful fetch of "no
  manifest" (`fetched_at` set, `manifest: null`). Grant signature checks are cached in
  memory by `BLAKE3(manifest JSON)` and re-evaluated against the configured metering keys
  (so a key change applies at once); `NsRow.grant_sig_ok` is informative. A namespace's
  domain must be a valid S-9.12.1 name; fetches are https only.
- **Enrollments.** An expired enrollment is `not_found` for `DELETE` as for `GET`.
- **Binary (S-15.4).** `metering-key generate` writes `<key_id>\n<hex 32-byte seed>\n`
  (mode 0600, never overwrites) and prints the `[[metering.keys]]` entry; `grant sign`
  reads that file (`--key-id` overrides) and prints `{namespace, metering, quota, grant}`.
- **Testing (S-16).** `TestServer` adds a deterministic test metering key
  (`key_id = "fsync-test"`, `testing::test_metering_key()`), `try_start`, `server()`
  and `testing::sign_auto_grant`; `testing::commit_batch` calls
  `domain::commit::commit_batch_in_process`, which the log component implements.

## Implementation note server-core-2 (HTTP core hardening)

- **Per-IP charging (S-7.12).** Every request is charged to exactly one bucket. The
  middleware charges `p:<ip>` up front unless the request claims a `FSync`/
  `FSync-Link` credential; such requests are charged by `auth::Authed` (account, link,
  or the IP on failure) or, on routes that never authenticate (discovery,
  `GET /v1/namespaces/{ns}`, `/oidc/*`, unknown routes and methods, and the peers' invite
  lookup/page and realtime upgrade), by the `auth::PublicIp` extractor, which those
  handlers MUST take. A bogus credential header therefore never bypasses the IP limit.
- **Idle buckets (S-12.1).** Housekeeping drops a bucket only when it has been idle for
  more than 1 h **and** has refilled to its burst, so dropping it never refills a
  long-period bucket (5/day) early.
- **Body limits (S-7.2).** The idempotency middleware buffers a request within the
  route's own limit (`auth::route_body_limit`: 32 MiB `POST /v1/keyring`, 8 MiB
  `POST /v1/spaces`, 1 MiB otherwise), checked from `Content-Length` first, and looks for
  an `id_token` member only in `application/json` bodies. The dev issuer's `Form`/`Json`
  endpoints accept at most 64 KiB (`oidc_dev::OIDC_MAX_BODY`).
- **Layer order.** Panics are turned into `internal` inside the CORS layer, so panic
  responses carry CORS headers (S-7.8). `http::with_middleware(routes, state)` applies the
  fallbacks and all cross-cutting layers.
- **JWKS (S-13.3).** Each issuer has its own cache. No lock is held across a fetch;
  concurrent misses on one issuer wait for a single fetch.

## Implementation note server-storage-1 (storage, quotas, workers: details S-9.4-S-9.7, S-10.6, S-12 left open)

- **API for the commit and keyring paths.** `domain::manifests::{check_manifest_ref,
  ref_manifest, unref_manifest}` (S-9.2 step 12, S-9.4.4; `ref_manifest` is what marks a
  manifest live), `domain::quota::{batch_quota, record_batch_quota, BatchQuota}` (S-9.2
  steps 11/14, S-9.5.4), `domain::retention::{space_retention, is_versions_none,
  prune_node_versions_none}` (S-9.2 step 12 `versions: none`). Checkpoint entries call
  `ref_manifest`; the truncation pass releases them (`unref_manifest`, S-9.7.3).
- **Dismantling manifests (S-9.4.5).** The S-9.4.5 re-check ("a new reference revived
  it") is safe only before any edge was removed. A queued drop is therefore *forced*
  once `next_index > 0`, or when it rolls back an incomplete registration (edges_hash
  mismatch, pending expiry): it always runs to the end. While a forced drop is queued,
  `check_manifest_ref` answers `missing_chunk`, and the edges call answers `unavailable`
  (503, `Retry-After: 1`) for that manifest or for a slice naming it as a chunk.
  `ref_manifest` cancels a queued drop that has not started (`next_index == 0`).
- **Edges.** A manifest listing itself as an edge is `invalid_request` (it would pin
  itself forever). At finalize, a marked own chunk of the manifest is revived (cleared
  and charged), otherwise a live root manifest's chunk (refcount 0, protected only by
  `mstate`) could be collected. Every accepted slice records `manifest_space[O, M, S]`.
  A chunk going 0 → 1 leaves the staged-expiry index; 1 → 0 of a chunk that has `mstate`
  and `mroot = 0` queues its drop (the cascade, in all cases, since only drops decrement).
- **Attribution on revival.** A marked chunk revived by *staging* is re-attributed to the
  stager (`space_id`, `namespace`, `writer` of the reservation, whose bytes become the
  usage); revival by an *edge* charges the row's stored attribution. Re-staging an
  unreferenced staged chunk restarts its 7-day window (`staged_ms = now`).
- **Sweeps.** `StagedChunks`/`Gc` act only when the owner row is still in the indexed
  state with the same timestamp, `chunk_ref = 0` and no `mstate[O, C]`; otherwise the
  index row is dropped (a chunk with `mstate` is re-marked when its drop finishes).
  `PendingManifests` drops its index row also when the manifest is referenced as an edge
  (`chunk_ref > 0`): the S-9.4.5 cascade removes it when its last parent goes (SI-12).
- **Counters** are released with clamping at 0 (`writer_used` of a purged space, rows
  already released); a `chunk_ref` that would go negative is `Corrupt`.
- **Upload (S-10.6.3).** At most 65,536 items per request (beyond: `invalid_request` at
  that item, the prefix is staged). The S-10.6.3 drain cap would abort honest uploads of
  many small chunks (framing is not counted in the budget), so the cap on total body
  bytes is `budget + 4,326,434 + 1 MiB + 78 × 65,536` (78 = largest item framing),
  checked before and after a failure. Item heads must be minimal (non-canonical lengths
  are `invalid_request`). A chunk repeated within one request is verified each time,
  spooled once, and staged at each occurrence (reservation consumed per occurrence, as for
  any resend). Verified bytes go to one spool file per request in `<data_dir>/tmp`, removed
  when the handler ends (also on disconnect). `failed.chunk_id` is the 32 zero bytes when
  the failing item's `chunk_id` was not parsed yet.
- **Reads (S-10.6.5).** A chunk entry without `first_segment`/`last_segment` is served
  whole without any shape check (K-1); with either bound, `segment_byte_range` decides.
  A `via` path that does not check out falls back to the upward search.
- **Reservations (S-9.5.2).** Checks run in the order 1-3 (`quota_exceeded`) then 4
  (`rate_limited`); the staging transaction re-checks that the reservation belongs to
  the same space and writer.
- **Retention (S-9.6.2).** Daily/monthly groups are per `(phase, UTC day | month)` over
  non-heads only. `versions: none` always uses `trash_days = 0`, whatever a plan or the
  instance says. A node without heads (never produced by commits) keeps its newest record.
- **Truncation (S-9.7.2/3).** The point is clamped to the head `seq`; positions of link
  members never count; each transaction runs under the space's sequencer (it rewrites
  `space_head`) and owns it until its outcome is known, even if the worker stops; the
  checkpoint release step runs on every pass, also when nothing was truncated.
- **Purge (S-9.13).** `link_token` and `reservation` rows of the space are found by
  scanning those tables (no per-space index); `devseq`, `devbatch`, `retention_cursor`,
  `overquota_day` and the space's `space_child` rows (as parent and as child) are deleted
  too. Usage of the space's chunks is released through the normal unref → drop → mark
  path, after which GC collects them.

## Implementation note server-spaces-1 (spaces, keyrings, logs, invitations, realtime: details S-9.2/S-9.3/S-10.5/S-10.7/S-11 left open)

- **Module layout.** `domain::commit` (S-9.2 `commit_batch_tx`, `append`,
  `commit_batch_in_process` for S-16.1), `domain::keyring` (S-9.3 `append_tx`,
  `append_keyring`, `create_space`), `domain::spaces` (reads, lease, checkpoints, delete),
  `domain::invites` (S-9.9, S-10.7), `domain::refs` (version-record insertion only),
  `domain::truncation` (positions, S-9.7.1). Manifest references, the over-quota rule,
  `versions: none` pruning and the truncation pass are the storage component's
  (`domain::{manifests, quota, retention}`, `workers::storage`; note server-storage-1);
  the commit and keyring paths call them inside their transaction.
- **S-9.2 ordering details.** `POST .../log` decodes the batch and compares its
  `space_id` with the path (step 2, `invalid_request`) before looking the space up, so a
  mismatching path is `invalid_request` even when the path space does not exist. The
  idempotent replay of step 3 additionally requires the space to still be readable by the
  caller (a deleted space answers `not_found`, S-9.13). The lease of step 5 is compared
  with the session's (account, device).
- **S-9.3 step 3.** "Must exist" includes a space created by a genesis entry earlier in the
  same request (S′'s epoch 0, checkpoint and batches name a space that does not exist
  before the request). The step-6.2 `n`/`prev` check runs explicitly before `apply`.
- **S-9.3 step 2 (replay).** The replayed response reports, per space in order of first
  appearance, the request's last entry index and its stored hash; every named space must
  still pass `authorize_space(Read)`. All entries committed but a batch not committed →
  `stale_keyring`.
- **Genesis members (S-9.3.1).** A root genesis may not contain `inherited = true`
  records; its person members must be active person accounts, its machine members follow
  the `member` add machine rules (registered in the signer's chain, future expiry). The
  inherited copies of a mounted genesis are checked for an exact match with the parent and
  K10 only (everything else was checked where they were added to the parent).
- **S-9.3.2 evaluation point.** "The subject's record in D" is D's record at the start of
  the request (for a D created earlier in the request: its genesis copy). An inherited
  add is required in D unless D already had a record for the subject. Ancestors for the
  "matching change" rule are found through `space.parent`, including spaces created in
  the request.
- **Notifications.** `POST /v1/spaces` sends `space_added` to every genesis person/machine
  member including the caller's account (the account bus cannot exclude one device).
  `invite_accepted` goes to the person members whose role is admin or owner.
- **Invites.** `email_lc` is the ASCII-lowercased invite email, byte-exact otherwise (the
  same rule as `email_index`, S-9.9). The per-invite send limit (S-7.12) uses the buckets
  `inv:<id hex>:m` (1/60 s) and `inv:<id hex>:d` (5/day), charged only after the send
  validated. An acceptance's device must be current in the chain (else `key_not_held`).
  `GET /invite/{id}` answers an HTML 404 page for unknown ids.
- **Leases.** `DELETE /v1/spaces/{id}` deletes the leases of the spaces it marks deleted.
- **`GET .../log` positions.** The authorization, range checks and position write (S-9.7.1)
  run in one write transaction before the read; the read (and the long-poll re-reads) are
  separate read transactions.
- **Realtime.** Requests `SUBSCRIBE`, `APPEND` and `KEYRING_APPEND` charge the per-account
  bucket (`rate_limited` REJECT); `LIVE` uses `live:<connection id>:<space hex>`. A
  subscription whose catch-up (gap or lag) finds its position truncated receives an id-0
  `REJECT seq_truncated` with `oldest_seq` and `space_id` and is dropped; a machine
  member's subscription stops pushing after its expiry (spec 7.9); a catch-up that fails
  authorization can require a reconnect (1001) as described in S-11.5. A `PROVE`
  without a pending refresh `HELLO` is `REJECT invalid_request`. Message types a client
  may not send (`CHALLENGE`, `WELCOME`, `ACK`, ...) are answered like unknown types.

## Implementation note server-spaces-2 (hardening: S-9.2 step order, desc(T), effect order, invite codes)

- **S-9.2 steps 7/8.** Step 8 (`keyring_len == expected` else `stale_keyring`) runs before
  step 7 (op epochs). Spec 6.4 step 2 is normative: a batch signed against an older keyring
  is `stale_keyring` even when an epoch entry since then makes its ops' epoch outdated (the
  usual case after a removal), so the client re-signs instead of treating the batch as a
  permanent `invalid_request`. With step 8 passed, the current epoch is the newest epoch at
  the batch's prefix, as step 7 already assumed.
- **desc(T) is active spaces only (S-9.3, S-9.3.2).** `space_child` rows of a deleted space
  stay until purge (S-9.13). The lock set of a keyring append and the descendants checked by
  membership propagation exclude spaces whose `status != active` (and with them their
  subtrees, which are deleted together). A deleted child therefore never requires an
  inherited change, which step 3 would answer with `not_found`.
- **S-9.3 step 11 effect order.** Per space: `Keyring`, then `Removed` for each removed
  subject, then `Batches`. A removed member's subscription stops right after the KEYRING
  push (S-11.5) and never receives batches committed in the same request.
- **Invite status precedence (S-10.7.1, S-10.7.3 step 1).** Send and accept check the
  stored status first (except for the matching retry in S-10.7.3) and the expiry
  second (`invite_expired`); an accepted invite past its expiry is `invite_used`. Listings
  and the public view keep S-9.9's derived `expired`.

## Implementation note server-storage-2 (storage hardening: reachability, edge graph, reservations, blob orphans)

Supersedes the parts of server-storage-1 it contradicts.

- **Reachability of edges (S-9.4.2 step 4, 6; spec 10.1, 11.3).** Besides `owner_chunk[O, C]`,
  every edge target and, on the final slice, the manifest's own chunk must be *reachable
  from S*: `space_chunk[S, C]` (staged in S or registered as an edge through S), or
  `space_manifest[S, C] > 0`, or an upward search through `medge_rev` (the S-9.4.7
  search, ≤ 4,096 manifests, depth 64, ≤ 16,384 visits per slice) reaches a manifest
  with `space_manifest[S, R] > 0`. Otherwise `missing_chunk`. Honest clients upload what
  the space-scoped `have` reports missing, so this costs them nothing; pages reused by a
  child after promotion (PT-8.7, registered through the parent) pass through the
  checkpoint root the child references. A writer of S2 can no longer attach (and then
  read, or probe for) chunks of another space of the same owner.
- **`manifest_space` (S-9.4.2 step 2).** Recorded only when `mstate` is created (as
  S-9.4.2 says) and by `ref_manifest`; server-storage-1's "every accepted slice records
  `manifest_space[O, M, S]`" is withdrawn. A slice for an existing manifest without
  `manifest_space[O, M, S]` is `missing_chunk`, except that a complete manifest that
  `check_manifest_ref` accepts for the caller (member of a space holding it, spec 10.4)
  answers its state; nothing is written in either case, so a resend never adds
  reachability.
- **Acyclic edge graph.** A slice may not name a manifest that is already an ancestor of
  M (found by the upward search from M; exceeding the search bound is also refused):
  `invalid_request`. Cycles would hold each other's refcounts above 0 forever, escaping
  both pending expiry and the drop cascade. With the graph acyclic every pending
  manifest held only by edges is released by its ancestors' drops or pending expiry, so
  `PendingManifests` keeps skipping manifests with `chunk_ref > 0`.
- **Reservations end with their upload (API Storage "Bytes not used are released when
  the upload completes").** After a `PUT` whose request MAC verified, staging ran (with
  or without a failure), the unused rest `bytes - consumed` leaves `acct_reserved`,
  `ns_reserved`, `writer_reserved`, and the reservation shrinks to `bytes = consumed`.
  The row stays until expiry so that a resend of the same request (client.md C-17.1)
  gets `reservation_exceeded` (re-reserve, C-17.4) rather than `invalid_request`.
  A request that stops before the server verifies the body can leave the reservation
  open. After an interruption or temporary error the client can retry with the
  same reservation. If it has expired or the server has already released it,
  the client reserves again on `reservation_exceeded` or `invalid_request`
  (client.md C-10.2, SI-20).
- **Metered reservations (S-9.5.2 check 1; spec 14.5).** The account-quota check and
  `GET /v1/me/usage` `account.reserved` use `Σ ns_reserved[O, ns]` over metered
  namespaces (computed per namespace like `account_used`), not `acct_reserved`, so
  reservations in a `metering: none` namespace use no account headroom. `acct_reserved`
  is still maintained (total of all reservations).
- **Blob orphans (S-10.6.3 step 5).** Step 5 runs in a detached task (a client
  disconnect cannot stop it between a `BlobStore::put` and its staging transaction).
  Before any file put, write `blob_delete[C]` under the stripe lock. The staging
  transaction clears it together with publication. If staging fails, try immediate
  cleanup of unowned files. After a crash or an ambiguous result, the worker can
  find the outstanding records without scanning the volume. It rechecks ownership
  under the same locks, including after retries that reclaim the file.

## Implementation note server-review-1 (final review: authorization, DoS bounds, interop)

- **Keyring appends are authorized (spec 14.2; S-8).** S-9.3 step 6 runs
  `authorize_space(Read)` for the first entry of every existing space a request extends:
  member, machine expiry, and the session device holds the membership's key (else
  `not_member` / `key_not_held`). An `account-key` entry is also accepted from a device
  holding the new key it names. A mounted genesis needs `authorize_space(parent, Admin)`
  (unless the parent is created by the same request); a root genesis needs the creating
  device to hold the key of the owner's record (`key_not_held`). Both run before the
  entry's signature is verified. A non-member signing a keyring entry now gets
  `not_member` (was `not_admin` from who-may-sign).
- **Parent key genuineness on the server (SEC-2)**: see the S-9.3.1 note after the
  checklist. A violation would otherwise commit an entry that every parent member's
  client rejects (`KeyringRule`), splitting the space.
- **Space creation over quota (SI-33)** is refused in the genesis rule for every root
  genesis, so `POST /v1/keyring` refuses it exactly like `POST /v1/spaces`
  (`quota_exceeded`). Other keyring entries stay exempt.
- **Work outside the single writer (DOS-2).** Before `run_write`, a `KeyringAppend` is
  pre-checked on a read snapshot: S-9.3 steps 2-5, `n`/`prev` chaining and log anchors of
  every entry (before any signature work), authorization, `KeyringState::genesis`/`apply`
  of every entry (signatures, K1-K9), the invite-create rules and parent key genuineness.
  The transaction repeats every check except the keyring entry signatures: the pre-check
  returns `(entry hash, signer key fingerprint)` for every entry it verified, and the
  writer's lookup reports those through proto `SignerLookup::sig_preverified`, so `apply`
  skips only the ML-DSA/Ed25519 check of those exact bytes (device validity, key holding
  and every rule still run). Batches of the request are still verified in the
  transaction only. A request is also charged one
  extra per-account rate-limit token per 32 entries or batches (capped at the burst).
  `POST /v1/sessions` encapsulates to the device key before its transaction, which only
  re-checks that the device is current with the same key.
- **Size bounds (DOS-1, INT-1).** A keyring entry is at most 16 MiB; a `policy` entry at
  most 64 KiB with at most 64 engines of at most 64 bytes (`KeyringState` keeps every
  policy); an invite `secret` at most 4,096 wraps. `GET .../keyring` and
  `GET /v1/accounts/{id}/chain` stop before 16 MiB (at least one entry, still at most
  10,000); realtime `KEYRING` pushes (backlog and live) target 2 MiB (at least one
  entry, at most 1,000). A response may thus be shorter than 10,000 entries without being
  the end: clients repeat with `after` until an empty response (client.md Implementation
  note client-22).
- **Realtime subscriptions follow authorization (AUTHZ-2).** After pushing a `KEYRING`
  event the connection re-runs `authorize_space(Read)` for that space (dropping the
  subscription, or refreshing a machine's expiry); every account chain append signals the
  account's connections to re-authorize all subscriptions (before any further push); a
  `LIVE` from a subscription past its machine expiry is `not_member`.
- **Owner reset ends its machines (AUTHZ-3).** When a reset takes effect, the sessions of
  its registered machines are deleted and their connections closed only
  where the machine account also identifies that owner.
- **Unauthenticated large bodies (DOS-4).** Routes above 1 MiB are Session-only: a request
  without a session credential (or with a link) is `unauthorized` before its body is read,
  in the idempotency middleware as well. Before `WELCOME`, a realtime message above 4 KiB
  closes the connection with 1009.
- **Chunk staging re-authorizes (TOCTOU-1).** Each chunk's staging transaction runs
  `authorize_space(Write)` for the uploading session.
- **Objections (DOS-3).** A batch notifies `checkpoint_objection` once per member account,
  however many objection ops it carries.
- **Enrollment client binding (SPEC-3).** `POST /v1/enrollments` requires `client_id` to be
  an `aud` value or the `azp` of the ID token (`invalid_request`), so the approving
  device's preselection (spec 4.2) sees an application identity the server checked. The
  spec does not say who checks this (spec issue).
- **Shared checks and formats (INT-3, INT-5).** S-9.2 steps 7-10 call proto's
  `check_keyring_current`, `check_epoch`, `check_device_seq` and `check_seen`; a
  `seen_seq` within the log without a `log_head` row is still rejected. The server's
  Hex, B64, `Time` and `Date` parsers delegate to `fsync_proto::json`.
- **Purge scans (ROB-6).** Reservations and link tokens have no per-space index; purge
  scans each table once, at most 1,000 rows per transaction, with a cursor kept between
  transactions (a restart scans again). No new tables, so the on-disk catalogue
  (`testvectors/server-store.json`) is unchanged.

## Implementation note server-spaces-3 (stale members and overlapping grants, S-9.3.1, S-9.3.2)

- **Stale members in a mounted genesis.** The parent keeps the record of a reset or
  suspended account, or of an expired service, until an admin removes it. The genesis has
  to copy that record exactly, so refusing it left no valid way to share another folder.
  The copy now needs only the exact match and K10. It gives no access: sessions of an
  inactive account are refused and `authorize_space` checks the copied expiry. A direct
  add, a root genesis and a `member` change keep all their checks.
- **Nearest direct grant.** A person or service can hold direct records in two nested
  spaces, R above C. D beneath C is reached through C, so its inherited record follows C:
  the nearest space above D where the subject's record is direct. A change of R's record
  requires nothing in D. Removing R's record leaves the access through C. A change or
  removal of C's record propagates as before.
- **Existing data.** Older clients and servers copied R's changes past C, so D can hold a
  role above C's, or no record at all. A request that changes the subject's direct record
  in an ancestor may set D to the role C grants (an add for a missing record). No stored
  entry is rewritten and log verification is unchanged.
- **Older clients.** The wire format is unchanged. Their inherited removals and lower
  roles still commit, with the old effect of narrowing access in D. A role in D above C's
  grant is `invalid_request`, so an older client cannot raise R's role above C's for such a
  member until it is upgraded. Clients do not check propagation across spaces, so
  older readers accept the new entries.
- **Falling back.** C's record can be replaced by an inherited copy of R's grant: remove,
  epoch, inherited add, and the same for each space beneath that follows C. The keyring
  rules always allowed this order, so older clients verify it. The server accepts the add
  only as an exact copy of the rights in the parent's record and the nearest direct grant,
  both as left by the request. A space in between without a record therefore blocks it.
  Clients use this for expired services (client.md note client-27). Servers from before
  this rule answer `invalid_request` and change nothing.
- **Not covered.** Only removing C's record while R still has one leaves the member in R
  only. C and D stay closed to them on the server, although R's mount key opens the new
  epochs. This is what an admin asks for by removing the grant.
- Tests: `http_spaces::overlapping_grants_follow_the_nearest`,
  `http_spaces::a_direct_grant_can_fall_back_to_the_one_above`,
  `membership::a_reset_member_does_not_block_sharing` and
  `machines::an_expired_service_does_not_block_sharing_a_folder`.

## Implementation note server-review-2: batch signers hold the membership key (S-9.2 step 6)

S-9.2 step 6 also requires the batch's signing device, which may be another current device
of the session's account, to hold the account key named by the account's member record at
`keyring_len`, at its current generation `>= key_gen` (proto `CurrentDevices::
check_key_held`), else `key_not_held`. `authorize_space` checks only the session's device.
Every client rejects a batch whose device does not hold that key (encoding.md note proto-3,
client.md Implementation note client-22), so committing one would fault the space for
everyone. A non-member names no key and is `not_writer` as before. Test:
`http_review::batch_signer_must_hold_membership_key`.

## Implementation note server-drive-1 (standalone host)

[Drive](../../../crates/drive/src/main.rs) combines the Sync router,
static app and a local identity service on one pinned origin. This is a
single-node demo. The [identity database](../../../crates/drive/src/identity.rs)
is part of the server backup. Setup invitations are single-use and expire
after 24 hours. A separate operator-issued invitation can register an
additional account without granting access to an existing space.

Use the serialized browser origin for Host and Origin checks and for links.
Persist the last address with the identity database. A change requires a
warning because browser keys and pending changes remain at the old origin.
See the [deployment guide](../../../drive/INSTALL.md) for proxy trust,
origin changes, backup and restore.
