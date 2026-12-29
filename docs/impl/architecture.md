# Implementation architecture

The Rust proof of concept implements the single-node profile of
[Draft 0.3](../../PROTOCOL.md). The [API coverage
guide](api-coverage.md) maps all 39 HTTP calls, the WebSocket upgrade and the
separate §13 client capabilities to source and tests. The [Drive
walkthrough](../../README.md) runs the Svelte application on that same server.

Use the draft for protocol requirements. The [spec issue register](spec-issues.md)
tracks ambiguities and changes proposed for interoperability. The
[decisions](decisions/) record the original milestone and subsequent amendments.
The current PoC adds conventions for documents, view discovery, typed metadata
and application streams. Clients using these features need compatible versions
of the reducer and the relevant application definitions. Route coverage alone
does not establish compatibility with another implementation.

## How a change reaches another device

1. A Rust application calls a local `Sync`, `Space` or `Node` handle. In Drive,
   Svelte sends commands and file handles to a worker running the same client
   in WebAssembly. The host supplies transport, storage, time and sign-in.
2. The client stages a change and any encrypted objects in a durable outbox.
   Local reads include queued changes. A successful local write can still be
   awaiting upload, rejected or blocked for recovery. [Offline selections](offline.md)
   protect current file and document copies separately from ordinary cache eviction.
3. The sync loop uploads chunks and manifest edges and submits signed batches.
   The server checks account chains, keyrings, roles, limits and log continuity.
   It orders batches per space and retains ciphertext. It can observe membership,
   sizes, references and access patterns. It does not execute application code.
4. Following devices verify the signed history, open operations and update local
   state. A [document edit](documents.md) goes through a fresh, bounded Loro
   engine. [Views](views.md) index the local tree and can publish encrypted
   Prolly pages. [Presence and provisional updates](live.md) travel separately
   over WebSocket and expire without changing durable content.
5. A signed checkpoint covers the tree and its application journal. A cold
   reader can load the root and fetch pages on demand after log pruning.
   Changed documents need [covering snapshots](document-checkpoints.md).
   A grant without history also requires work from the grantor. Current file
   and blob keys are rewrapped, live documents start fresh histories and
   applications decide which current state to republish.

## Crates

| Crate under [`crates/`](../../crates/) | Target | Responsibility |
| --- | --- | --- |
| `fsync-crypto` | Core | Suite 1 signatures, KEM, encryption, hashing, key derivation, wrapping, master keys and padding |
| `fsync-proto` | Core | Deterministic CBOR, IDs, JSON API types, signed structures, account, keyring and log checks, realtime frames |
| `fsync-chunk` | Core | Keyed content-defined chunking, sealed containers, manifests and edge lists |
| `fsync-prolly` | Core | Encrypted ordered maps, page I/O traits, scans, diffs, incremental changes and root hashes |
| `fsync-tree` | Core | Node and directory maps, file versions, metadata, verified document digests, optional sealed stream journal and checkpoint state |
| `fsync-document` | Core | Loro 1.x rich text, string fields and lists, peer ownership, bounded import, snapshots and canonical state |
| `fsync-client` | Core | [SDK](decisions/client.md), sync, local replica and outbox, objects, identity, sharing, [machine grants](machines.md), pins, live updates, documents, views, [typed metadata](typed-metadata.md), [logs, reducers and blobs](streams.md) |
| `fsync-sqlite` | Native and Wasm | Optional [application database](sqlite-example.md) built on encrypted streams, with local SQL, conflict resolution, schema versions and import/export |
| `fsync-issuer-keys` | Native | Cached signing keys of an identity provider, shared by the server and Drive |
| `fsync-client-native` | Native | File store, clock, HTTP via reqwest and rustls, WebSocket via tokio-tungstenite, runtime adapter and CLI |
| `fsync-web` | Browser | Drive worker adapter via wasm-bindgen, browser storage and networking callbacks |
| `drive` | Native | Self-hosted executable serving the Svelte app, local account service and Sync endpoints on one origin |
| `fsync-server` | Native | axum and Tokio, SQLite metadata, local immutable files, sessions, HTTP and WebSocket, quotas, retention and garbage collection |
| `fsync-e2e` | Native | Real loopback server, test issuer, mailbox, independent clients, integration tests and [runnable examples](../../crates/fsync-e2e/examples/) |
| `fsync-bench` | Native | [Tree-at-scale measurements](benchmarks.md) and reproducible generators |

## Two uses of SQLite

The server's SQLite database holds protocol metadata. The optional client
adapter runs a separate application database on each device. SQL executes
locally. Each transaction queues encrypted logical changes in a named stream.
Columns use multi-value registers, integer counter deltas, observed-remove
sets or Loro text. Clients can inspect conflicts and rejected changes before
resolving them. An app supplies a trusted schema or explicitly publishes
a description for review. Migration creates an independent version.

Only authorized members can open an earlier sharing period. Publishing the
current rows and advertising a schema after a grant are explicit operations.
A standalone SQLite export contains plaintext visible rows. Protect that file
separately. The [Rust example](sqlite-example.md) exercises offline edits,
reconciliation and replay on a new device.

## Portability and storage

- The seven core crates target native systems and `wasm32-unknown-unknown`.
  Keep them free of OS-specific networking, files, task runtimes and SQLite.
  Use pure Rust dependencies on Wasm, host-provided clocks and `getrandom`
  with `wasm_js`. Async host traits permit non-`Send` futures. Public client
  handles hide host types. See the [host interface](../../crates/fsync-client/src/host.rs).
- The optional SQL adapter uses bundled SQLite via rusqlite. The Wasm build
  also needs Clang and LLVM tools. [`drive.sh`](../../drive.sh) prepares that
  toolchain and the matching wasm-bindgen CLI. `./drive.sh test-wasm` runs
  the client, document, SQLite, Prolly and tree tests in Node.js.
- The [browser host](drive.md) encrypts IndexedDB replica data and uses
  Web Locks for a single writer. The native file store depends on host
  protection. Loading Drive or signing in again needs a connection.
  [Browser tests](../../drive/tests/) exercise the app, worker and server
  together. [Drive checkpoint pages](drive-storage.md) use an optional
  compact encoding. The generic SDK defaults to v1.
- Mobile targets can be type-checked separately. This repository ships no
  native mobile application, UniFFI or napi package. The Drive adapter
  exposes the commands needed by that app.

## Deployment limits

The server stores one file per chunk with `min_pack_bytes = 0`. Physical
packing, PostgreSQL, S3, FoundationDB, WebTransport, region or instance
moves and passkey recovery remain outside this profile. Application stream
compaction and SQLite migrations operate at the client layer. Links are
read-only and do not follow mounts. The self-hosted demo uses local accounts
and self-delivered invitations. The scale benchmarks measure storage engine
workloads and make no claim about browser capacity or production readiness.

## Engineering conventions

Use Rust 2024, the workspace dependencies and the workspace unsafe-code ban.
Keep errors typed and validate network and disk inputs. Record protocol
decisions and domain separators alongside their owning formats. Link tests
to the relevant draft section, retain applicable [test vectors](../../testvectors/)
and run Clippy with warnings denied.
