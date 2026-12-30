# Transfer files and application data with Sync

Use `Space::put` in Rust or `space.put` in the [browser module](../../crates/fsync-web/browser/index.ts).
Both take a source and commit the write to the local replica. The client
prepares chunks, schedules uploads and retries interrupted work. A second
device can read the new version once it has received the verified log entry.

| What the app needs | Browser | Rust |
| --- | --- | --- |
| Save a file, creating missing folders | `space.put(path, file)` | `space.put(path, source, opts)` |
| Save several files together | `space.putMany(inputs)` | `space.put_many(inputs)` |
| Replace only a known version | `put` with `expectedVersion` | `node.write_if_current` |
| Watch a directory | `space.watch(path, receive)` | `sync.events()` and `space.list(path)` |
| Stream to a destination | `space.readTo(path, writable)` | `node.read_to(&mut sink)` |
| Save several files | `space.readManyTo(outputs)` | `fsync_client_native::save_files` |
| Keep a file or folder offline | `space.pin(path)` | `space.pin(path, true)` |
| Store immutable app data | `space.putBlob(name, data)` | `space.blobs().put(name, source, media)` |
| Sync SQL transactions | `space.sqlite.open(name, schema)` | [`fsync-sqlite`](sqlite.md) |
| Wait for one space's writes | `await space.flush()` | `space.flush().await?` |

## Browser

### Install the package

From the workspace root, build the SDK with the [browser build tools](../../drive/INSTALL.md)
and Python 3.10 or later.
The packager reads the license notices from the Rust toolchain and the Cargo
dependencies. Cargo may download missing crates.

```sh
python3 scripts/package-sdk.py
(cd dist/sdk && sha256sum -c fsync-browser-0.1.0.sha256)
```

The command writes an npm archive, a static-site ZIP and a checksum file
to `dist/sdk/`. Pass `--files-only` to omit SQLite or `--scalar` to build
without Wasm SIMD. The options can be combined. Each variant has separate
filenames. Choose one per app. The package has no runtime npm dependencies.
The `gitHead` field in its `package.json` records the source revision. It ends
in `-dirty` if the build included local changes.

In the application directory, install the archive from its actual location.

```sh
npm install /path/to/fsync-browser-0.1.0.tgz
```

Import `{ openSync }` from `"@fsync/browser"` and call it in the browser.
The [example build](../../crates/fsync-web/example/build.sh) installs
the archive in an empty project offline. Vite can rename the workers and module,
including when the app lives under a path prefix. Keep all four assets
on the application origin. Use the static option if your bundler cannot
resolve `new URL(..., import.meta.url)` assets.

For a static site, unpack `sync-browser-sdk.zip` at `/sync/` and use
the import below. Keep `index.js` revalidatable,
and retain previously referenced assets while old tabs are open.
Serve `.wasm` as `application/wasm` in either deployment. Use a secure
context such as HTTPS or a loopback development origin.

For local development, `./drive.sh build-sdk` builds just the module and its
types under `crates/fsync-web/dist/`. Copy the whole directory. Set
`SYNC_WASM_SQLITE=0` or `SYNC_WASM_SIMD=0` on that command for a smaller or
scalar build. The package script uses its own flags.

[Register the application's origin and client ID](../browser-apps.md#add-a-first-party-browser-app)
on Sync. Use a fixed API origin and allow the application's workers, Wasm,
HTTP and WebSocket connections in its content security policy. Serve only code
you trust on the application origin. It can read opened files and keys.

### Open a device

```js
import { openSync } from "/sync/index.js";

const sync = await openSync({
  origin: "https://sync.example.org",
  clientId: "music-web",
  namespace: "org.example.music",
  account: signedInUser.id,
  label: "Music on this browser",
  getToken: fresh => session.getToken(fresh),
  onEvent: event => showSyncEvent(event),
  onActivity: activity => showRates(activity.upRate, activity.downRate),
  onError: error => showDeviceError(error),
});
const state = await sync.begin();
```

The app supplies the user, [sign-in grant](../browser-apps.md#add-a-first-party-browser-app)
and UI callbacks. Use a stable account identifier. `getToken` returns a
token for this account or `null` if none is available. `fresh` requests
a new sign-in. An existing device can open its saved replica offline.
The callback has 30 seconds. For a longer sign-in, return `null` and open
Sync again with the new grant. If the callback fails or takes too long,
`onTokenError` receives the error. Sync continues with the device's own
proof where a token is optional.

For a single Sync identity login or OIDC exchange, import `fromLogin`
from the SDK. Record `const start = Date.now()` before the request.
Pass `getToken: fromLogin(grant, start)` with the returned
`{token, lifetime}`. The lifetime is in milliseconds. The callback stops
supplying the grant before it expires. An enrolled device can renew its session with a
signed proof while the server's policy allows it. If the server requires
a new login, the callback returns `null`. Use a custom callback to
prompt for fresh credentials. Never replay a fixed token indefinitely.

Keep the same origin, account, client ID and namespace across reloads.
An optional `password` protects the local device and must be supplied on
each open. Automatic protection lets supported tabs share a worker.
With password protection or without worker sharing, close the other
writer before reopening the same replica. `openSync` waits a few seconds
for a tab that is reloading or closing, then rejects with a
`DeviceBusyError` if the replica is still in use.

| `state.phase` | Next step |
| --- | --- |
| `ready` | Check `state.access`, then open a space. Sync starts the background loop. |
| `backup` | Show `state.text` privately. Ask the user for the two `state.groups` and call `sync.confirm([[number, answer], …])`. Number from one, including the prefix. |
| `newDevice` | Call `sync.requestEnrollment()` or restore with `sync.recover(key)`. |
| `pairing` | Show the code and fingerprint. On an existing device, compare both and check the requesting app. Let the user choose the key, then use `sync.approve(request, key)` or `sync.decline(request)` with an entry of `sync.enrollments()`. On the new device call `sync.awaitEnrollment()`. |
| `removed` | This browser was removed from the account. Offer the user a copy of each change in `sync.pending()` that has `files` with `sync.exportPending(write)`. After explicit confirmation, `sync.forgetRemoved()` deletes the old replica and closes it in every tab. Call `openSync` again to enroll a new device. |

The SDK always requests full account access. The user decides on the
approving device, and Drive preselects **App's own data** for most apps.
Tell your user which choice your app needs before you show the code.

| `state.access` | Meaning |
| --- | --- |
| `primary` | The device holds the primary key and can open every space of the account. |
| `own` | The device has a separate key and opens only spaces created with it. Two browsers approved this way do not share data. A space with the same name in the account can exist without this device being able to open it. |
| `plaintext` | The device signed in for server-readable spaces only. Call `sync.requestEnrollment()` to ask for the encrypted ones. |

If your app needs `primary` but got `own`, do not open or create a space.
Explain the choice and let the user start over: they remove the device in
Drive under **Devices**, you handle the `removed` phase as described above,
and then request approval again. An approved key cannot be changed in place.

If your app approves other devices, show both keys, preselect
`request.preselect` and pass the user's choice. `"primary"` gives an app
full account access, including to other apps' data and device settings.
Without a key, `approve` grants what was requested. It never grants more.

A request stays open for 15 minutes. All tabs show the same code, and
`awaitEnrollment` resolves in each of them after one approval. It keeps
waiting through short network and server failures. After 15 minutes of
failures it rejects with the last error. Call it again to continue: an
approval still counts then. `sync.cancelEnrollment()` ends the wait in
every tab. These calls then reject, as for a declined request.

`begin` returns `ready` with the local data while the server is offline or
fails with a temporary error. It still refuses a device that the server
rejects, and Sync repeats the check once the server responds.

A pending account reset leaves enrolled browsers ready to sync. Show the
date in `(await sync.status()).resetAt` and watch status events for changes.
The value is in Unix milliseconds. It is `null` when no reset is known.
A device with the primary account key can call `await sync.cancelReset()`
before that date. Keep drafts until the server confirms a completed reset
or device removal. A failed sign-in alone does not prove either.

Check `error.name` to decide what to do about a failure.

| `error.name` | Meaning |
| --- | --- |
| `AbortError` | The request was cancelled or the client closed. |
| `DeviceBusyError` | Another tab or worker holds the replica. Close it or try again. |
| `DeviceRemovedError` | This device was removed, or another tab cleared it. Open Sync again and handle its phase. |
| `OfflineError` | The server cannot be reached. Local changes stay queued. |
| `SignInRequiredError` | The server needs a new sign-in and `getToken` returned no token. Sign in and open Sync again. A removed device also reports this until a sign-in can confirm the removal. |
| `UnknownOutcomeError` | The client closed before confirming a local change. Check the saved data before repeating it. |
| `NotFoundError`, `QuotaExceededError`, `VerificationError` | The content is missing, storage is full or the data failed verification. |

Handle the phase returned by each step. Do not log recovery material, tokens
or enrollment details. The [two-device test](../../drive/tests/benchmark/sdk.ts)
automates these steps only for disposable local accounts.

### Save and read

```js
const space = await sync.space("Library");
const stop = space.watch("/", renderDirectory, {onError: showFileError});
const {id, write} = await space.put("/tracks/live.flac", file, {
  signal: controller.signal,
  onProgress: bytes => showPrepared(bytes, file.size),
});
await space.flush(); // Optional. The local save already returned a receipt.
stop();
```

Subscribe to a path that exists, or start with `"/"`. For a list of
files, use one `putMany`. Paths must be distinct and target the same
space. The result has ordered `ids` and one `write` receipt. The local
write is atomic. A batch beyond the server limit fails as a unit. Split
larger collections into smaller selections when atomicity across the
entire collection is unnecessary.

```js
await space.putMany(files.map(file => ({path: "/" + file.name, file})));
const info = await space.stat("/concert.flac");
if (info?.version) {
  await space.readTo("/concert.flac", await destination.createWritable(), {
    version: info.version,
    onProgress: bytes => showSaved(bytes, info.size),
  });
}
```

The destination can be any `WritableStream<Uint8Array>`. Sync waits for
each write, closes on success and requests an abort on failure. The
destination owns publication of the result. Use a temporary destination
if a partial result would be unsafe. `readManyTo` opens destinations only
when a slot is available. Each read uses the revision in the metadata
passed to `open`, even if the file changes while the destination opens.
For files up to 256 KiB, Sync can start reading while `open` is pending.
The group is limited to 24 files and 1.5 MiB of declared content.
Larger files wait for their destination and use the full transfer window
on their own. Each destination closes independently.
If a picker fails, the batch is cancelled or the client closes,
Sync stops the other reads and aborts any destination that opens later.
Earlier completed files stay in place.

Pass a function that opens each destination on demand. In this example,
`names` contains distinct files at the root of the space. A completed
save replaces any same-named file in the chosen directory.

```js
await space.readManyTo(names.map(name => ({
  path: "/" + name,
  open: async () => (await directory.getFileHandle(name, {create: true})).createWritable(),
})), {signal: controller.signal, onProgress: showSavedBytes});
```

Choose a destination based on what the user needs. For offline access
inside your app, `space.pin(path)` keeps a verified copy in Sync. For a
small export to the browser download manager, the [export example](../../crates/fsync-web/example/exports/browser-download.ts)
uses `space.read` for a single file and `space.readManyTo` for a ZIP.
It needs `fflate` for the archive. It buffers the output in memory and
returns once the browser receives the download request. Keep using
streams for large files. A separate export contains plaintext and
can outlive the replica.

`space.read(path, {range: [start, end]})` returns a Blob in memory.
The end is exclusive. Prefer `readTo` for a whole large file. For an
existing version, pass `{version}`. To guard an edit with the version
you opened, pass `{expectedVersion: info.version}` to `put`. Other
devices may still make concurrent edits. Check `stat().conflict`.

### Receipts and progress

* `write.space` and `write.intent` identify a durable operation. Treat
  IDs and log sequences as opaque strings. `write.bytes` counts input
  bytes. `write.pendingBytes` is a snapshot of queued encrypted bytes.
* For a small commit, `onEvent` can also receive `{type: "usage", space,
  seq, account}`. Match it to `committed` by space and sequence. The
  account includes the plan and decimal strings for `used`, `reserved`
  and `quota` in bytes. Rust emits `Event::AccountUsageUpdated` with
  numeric byte counts. Use these server totals for display. A log
  sequence orders changes within one space only. An older host or a
  staged upload can finish without this event.
* `onProgress` counts prepared input or delivered output. `onActivity`
  reports aggregate device rates in bytes per second. Browser uploads
  count completed requests, so their rate changes in steps.
* Install a listener for `committed` and `blocked` before starting work.
  `space.pending()` lists unsettled writes after a restart. Zero remaining
  bytes can still mean a manifest or log entry needs confirmation.
* `space.flush()` rejects on a connection failure or a blocked write.
  `sync.flush()` covers all followed spaces and returns status. Check
  `pending`, `blocked`, `faults` and `updateRequired`. The last field lists
  IDs of spaces whose verified policy needs a newer app. Show an update
  warning even with an empty queue and a connected WebSocket. Other spaces
  can still sync. Preserve local data when updating the client.
  `historyIncomplete` (Rust `Status::history_incomplete`) lists spaces where
  this device can still sync but lacks records needed to check or create
  checkpoints. Show a warning even with an empty queue. Keep uploads enabled
  and disable checkpoint creation for the affected spaces. Sync retries on
  its own. If the warning persists, save any unsent edits and confirm that
  another device has the files before pairing a fresh copy.
  Rust exposes `updateRequired` as `Status::update_required`. Check the initial
  status and subsequent status events. A policy change can leave the file
  log unchanged. Keep the client open to make progress.
  A closed browser resumes durable work when reopened.
* An `AbortSignal` can stop a read or cancel staging. Once the local
  commit begins, await the result. Use `sync.discard(write)` for a
  cancellable queued write. Discarding a batch affects every file in it.
  `sync.retry()` retries blocked operations. Neither undoes a published edit.
* `sync.pending()` lists unsettled writes in every space. If a write is
  blocked, `sync.exportPending(write)` returns its staged files as
  `{name, data}` with a Blob in memory. The write stays in the queue.
  Skip writes with `files: 0`, such as a new folder, a move or a
  deletion. They have nothing to export. A blob is named
  `unsynced-blob.bin`. A SQLite change is raw `unsynced-change.bin` data
  that the SDK cannot import. Export the database with `db.export()` for
  a readable copy while the space is open.
* Release subscriptions and call `await sync.close()` when finished.
  Closing releases this connection and keeps its replica on the device.
  It reports local saves already in progress, including those of other
  tabs that are closing, and gives up on a stalled network after about
  two seconds. The outbox resumes on the next open.

### Offline storage

The browser keeps up to 128 MiB of encrypted data in its opportunistic
cache, or 8 MiB if the worker cannot check storage estimates. Sequential
reads larger than the budget bypass it. If staging runs out of room,
Sync can evict cached copies and retry the affected write once. A later
read may need a connection. A pin is an explicit device-local selection
with a separate budget. Wait
for `ready` and check `skipped` when pinning a folder. Nested mounts
need their own selections. `sync.pins()` lists selections and usage.
`sync.refreshPins()` checks the current tree and refreshes changed
copies. `sync.unpin(item)` works by ID after a rename. Files, folders
and databases can all be pinned. Keep enough quota for pending work.
Clearing site data or browser eviction of the entire origin can erase
unsynced edits. Keep a separate backup.

### SQLite and application blobs

The default package includes SQLite. Each client opens the same
application-defined schema. Use `create` once if other devices should be
able to discover the schema. `open` uses the definition supplied by
your app. Review a discovered or imported schema before using it.

```js
/** @type {import("/sync/index.js").Schema} */
const schema = {
  version: 1,
  ddl: "CREATE TABLE tracks(id INTEGER PRIMARY KEY, title TEXT, plays INTEGER, cover BLOB)",
  rules: [{table: "tracks", column: "plays", merge: "counter"}],
};
const db = await space.sqlite.open("library", schema);
await db.execute("INSERT INTO tracks VALUES (?, ?, 0, ?)", [1, "Live", coverBytes]);
await db.execute("UPDATE tracks SET plays = plays + 1 WHERE id = ?", [1]);
await space.flush();
await db.refresh();
const {rows} = await db.query("SELECT title, plays FROM tracks");
await db.close();
```

Route writes through the handle. `query` reads the current local snapshot.
On a space change, refresh the database and inspect `db.state.conflicts`.
Counter increments from separate devices add together. Register, set
and text rules have different merge behavior. BLOBs cross the worker
boundary as typed arrays and large integers use `bigint`. Bind a whole
number as a `REAL` with `{real: value}`. This is required from 2^53 to
2^63, where a plain number could be a rounded integer. `db.adjust` takes
the same values to repair a conflict. For schema support, row identity, import, conflict handling and payload limits, see
[SQLite sync](sqlite.md) and the [working example](../../crates/fsync-web/example/library.ts).

For a large independent attachment, use `space.putBlob(name, blob)`.
Store its returned `id` in a row or document and use
`space.getBlobTo(id, writable)` to retrieve it. A blob upload and a SQL
transaction are separate writes. A device can refresh the database
without downloading the attachment. If every device needs the payload
immediately, check [the attachment measurements](benchmarks/README.md#sqlite-attachments)
for the cost of the extra write and fetch. The [stream and blob guide](streams.md)
describes retention and access after sharing.

## Rust

In a native app next to a checkout named `sync`, add the two crates to
the app's `Cargo.toml`. Keep the Sync workspace together so Cargo can
resolve the crates' internal dependencies.

```toml
[dependencies]
fsync-client = { path = "../sync/crates/fsync-client" }
fsync-client-native = { path = "../sync/crates/fsync-client-native" }
tokio = { version = "1", features = ["macros", "rt"] }
```

Run the client inside Tokio. Pass a stable, private storage directory for
this device and the application's ID token provider. Construct the config
with `SyncConfig::new(origin, namespace, client_id, label)`. Use the same
values each time the application opens this replica.

```rust
use fsync_client::{IdTokenSource, Sync, SyncConfig};
use fsync_client_native::native_host;

async fn open_device(
    config: SyncConfig,
    data_dir: &std::path::Path,
    tokens: impl IdTokenSource + 'static,
) -> Result<Sync, Box<dyn std::error::Error>> {
    let host = native_host(data_dir)?.with_id_tokens(tokens);
    Ok(Sync::open(config, host).await?)
}
```

An existing device can also use `fsync_client_native::open_native` when
no interactive login is needed. On first use, sign up or request enrollment
and finish device approval. See [native sign-in](../oidc.md#pair-a-rust-client-with-drive).
After setup, get the space with `let space = sync.space("Library").await?;`.
A short-lived command can save and flush directly. For a persistent app,
run `sync.run()` on a local executor to follow remote changes. The
[two-device Rust example](../../crates/fsync-e2e/examples/transfers.rs)
includes setup, multi-file writes and byte verification.

```rust
use std::path::Path;
use fsync_client::Space;
use fsync_client_native::{file_source, save_file, FileMode};

async fn copy(
    space: &Space, input: &Path, output: &Path,
) -> Result<u64, Box<dyn std::error::Error>> {
    let source = file_source(input).await?;
    let node = space.put("/video.mp4", source, Default::default()).await?;
    space.flush().await?;
    Ok(save_file(node.read(None), output, FileMode::CreateNew).await?)
}
```

`file_source` reads incrementally. For regular files, it checks the
observed length and modification time. Use an immutable snapshot for
a source with concurrent writers. `save_file` publishes via a temporary
file beside the chosen destination. Use `FileMode::Replace` only when
overwriting the destination is intentional. `Writer` adapts a Tokio
writer for `read_to`. Flush your own writer afterwards.

* `space.put_many(vec![(path, source, options), …])` groups upserts in
  input order. `parent.create_files` creates new siblings only. For
  multi-file downloads, supply distinct local paths to `save_files`.
* `let job = sync.transfer()` creates an optional handle. Wrap one
  operation in `job.run(space.put(...)).await`. A clone can call
  `progress()` or `cancel()` while it runs. Keep polling to completion.
  `cancel()` returns false once committing starts. After a successful
  put, `progress().intent` identifies the outbox entry and
  `TransferPhase::Synced(seq)` confirms it in the verified log.
  `Space::cancel_pending` is a separate operation on an eligible intent.
  If the caller is dropped while committing, a clone reports `Pending` or
  `Cancelled` once the sync loop or `flush` has checked the outbox.
* `space.blobs().put` and application streams use the same staging
  machinery. SQL transactions guarded by a specific log head keep their
  publication checks. Large inputs are prepared outside the space lock.
* For a custom native transport or store, wrap `Host::new(...)` with
  `fsync_client_native::with_native_transfers`. On a portable host the
  optional `TransferWorkers` trait supplies trusted local helpers.
  `LocalStore::commit_blobs` can combine a durable group and its metadata.
  `replace_cache` can atomically evict old cache entries in that write.
  Both have portable defaults.

## What Sync does automatically

When the server advertises `limits.commit_bytes`, the SDK can send
a small change and all its files in one request. It also uses this path
for a small SQLite change. See [small writes](small-writes.md) for the
size limits, retry rules and measurements.

You can start independent saves together. The SDK can group adjacent
file writes to different nodes in one space. Each save keeps its own
local receipt. You can cancel it until the SDK signs the group.

```js
const saves = await Promise.all([
  space.put("/intro.txt", new Blob(["First song"])),
  space.put("/outro.txt", new Blob(["Last song"])),
]);
await space.flush();
```

Rust callers can start several `Space::put` futures together. If your
host must read the files one at a time, hold `sync.group_file_writes()`
while you queue a short selection. Drop the guard to wake the sender.
An explicit flush can still send the files at any time. If your app
needs all files to succeed together, use `putMany` or `Space::put_many`.

A connected client can send **durably staged encrypted chunks**
while reading a large input. This can consume bandwidth and leave
unreferenced ciphertext on the server if a save is cancelled. The
manifest, edges and signed changes wait for the local commit.
`Host::with_upload_policy(UploadPolicy::AfterCommit)` delays all upload
traffic until then. Explicit transactions use this behavior already.

A host with direct access to quota information can use
`Host::with_upload_preflight`. It also delays uploads until local commit.
After the server reports which chunks it has, the callback gets a space ID
and the number of missing bytes for a file or group of small files. This
includes the manifest and counts each missing chunk once. Returning a
quota error blocks the write before the first group goes out. Retrying
checks again. Normal clients skip the callback. This adds no wire calls
and leaves the server's reservation checks in place.

Without a running sync loop, one large write at a time can overlap
preparation and upload. When the write returns, the temporary worker
stops and the next flush checks what arrived. For a sequence of writes,
`sync.with_transfers` can keep one worker alive through the final flush.
Dropping the command stops its outstanding requests. Committed files
stay in the outbox until confirmed.

Workers scan and seal batches within a memory budget. Uploads probe the
link, group short writes, and persist the contiguous acknowledged prefix.
After interruption the outbox rechecks which chunks the server holds.

If the server rate-limits a chunk read or a shared media fetch, the SDK
tries the same request up to two more times. It keeps a batch together.
Closing one preview leaves the other readers in the batch running.
Each retry waits for the server's `Retry-After` delay, or uses a short
backoff if the server gave no delay. A requested wait over ten seconds
returns the error to the app. Honor the delay before trying again.

Reads fetch ahead within a bounded window and deliver verified bytes to
the sink in order. A temporary network interruption can resume at an
undelivered range of the same version. If the read ultimately fails,
reopen a fresh destination or request the remaining range of that exact
version. Drive handles the conflict UI and assembles ZIP archives.
If a server lacks the optional commit route, the SDK still uses the
ordinary storage and log calls.

## Run the checks

From the root of the workspace, use the [build prerequisites](../../drive/INSTALL.md).
Browser tests start temporary API and application origins and use two
isolated disk-backed browser profiles. They do not need an existing account.
The SDK tests build the standalone module and example. To check the
Drive UI in a fresh checkout, use `./drive.sh build` to generate its
own worker bindings and run the Svelte checks. The SDK test that
removes a device on a real server also needs that build. It uses the
Drive UI for the removal and is skipped without it.

```sh
./drive.sh test-sdk
SYNC_WASM_SQLITE=0 ./drive.sh test-sdk
cargo run --release --locked -p fsync-e2e --example transfers -- ./video.mp4
```

The native command accepts one or more local files and prints JSON.
It uses a fresh local server and two enrolled devices. `committed_s`
measures the first device's flush, `visible_s` includes the peer's
refresh and `download_s` measures the save. Byte comparisons run
outside these timers. See [the benchmark instructions](#measure-the-browser-client)
to compare a standalone browser app with Drive.

### Measure the browser client

See the [recorded comparisons](benchmarks/README.md#sync-clients) for
individual trials, storage backends and the offline report. From the
repository root, run a paired benchmark with disposable local storage.

```sh
./drive.sh bench-sdk
```

This builds both apps and the same API and web server for both. The default
is five trials with 1, 10 and 100 MB files and a selection of 24 small files
on a simulated gigabit link. Each trial uses the same inputs for both apps.
They alternate which runs first. Run on a quiet machine for repeatable times.
The launcher prints a fresh results directory under the Cargo target directory.
Open `comparison.html` from that directory for an offline graph of this run.
Select a transfer to inspect the two medians and expand its individual trials.
The launcher also keeps both JSON Lines files and `comparison.txt`. It removes
the generated inputs. A failed transfer, a mismatched trial or a comparable
median over the 10% slowdown limit returns a nonzero status. A complete
comparison still produces the graph when a median exceeds the limit.
The comparison never replaces an existing HTML file.

By default the limit covers every upload and the downloads that both apps
stream to browser storage, which Drive does above 64 MiB. Below that size
Drive uses the browser download manager, and it saves a selection as a ZIP.
The SDK writes separate files to browser storage. Those times are reported
without a limit, because Drive's extra work can hide a slower SDK. To check
them too, [run both apps through the download manager](#export-to-the-browser-download-manager).

The default example bundles the installed package with Vite. To measure a
direct ES module import, run `SYNC_SDK_STATIC=1 ./drive.sh bench-sdk`. This
serves the built SDK files unchanged on the example application's origin.
The same setting works with `./drive.sh test-sdk`.

To change the link profiles, sizes and repetitions, set the benchmark
variables before running the command. For example, include a 1 GB file
on a local connection and a 150 ms round trip.

```sh
DRIVE_BENCH_NETWORKS=local,remote DRIVE_BENCH_MB=1,10,100,1000 \
  DRIVE_BENCH_REPEAT=3 ./drive.sh bench-sdk
```

For the bandwidth drop test use `DRIVE_BENCH_SLOWDOWN=1 ./drive.sh bench-sdk`.
This defaults to fiber, 200 MB and single files only.

The file tests accept whole decimal sizes from 1 to 5,000 MB. Set
`DRIVE_BENCH_MB=4295` to cross the 4 GiB boundary. Use a disk-backed
browser with streaming saves and enough free space for the input, sender
replica, server and receiver. The verifier checks each saved file in
4 MB blocks. The size limit applies to the benchmark's input generator.

### Compare save destinations

For data that an app will read in blocks, a stream writing to its
IndexedDB store can avoid opening a handle per file. A file handle
creates an individual file that the app can open again by name.

To measure that choice, run the standalone app with the same inputs
and both destinations. This example uses Bash. Each trial opens new
profiles for the selection and a second pair for the three single files.

```sh
(
  set -e
  out=$(mktemp -d)
  echo "$out"
  export DRIVE_BENCH_FILES="$out/input" DRIVE_BENCH_NETWORKS=fiber
  export DRIVE_SDK_BENCH=1 DRIVE_TRANSFER_BENCH=1 DRIVE_SELECTION_BENCH=1
  export DRIVE_BENCH_MB=1,10,100 DRIVE_BENCH_REPEAT=1
  for trial in 1 2 3 4 5 6; do
    order="opfs indexeddb"
    if (( trial % 2 == 0 )); then order="indexeddb opfs"; fi
    for dest in $order; do
      DRIVE_BENCH_FIRST="$trial" DRIVE_BENCH_OUTPUT="$dest" \
        DRIVE_BENCH_REPORT="$out/$dest.jsonl" \
        ./drive.sh test-sdk --grep 'standalone client (files|selection)'
    done
  done
)
```

The default uses Chromium on disk. To use an installed Firefox build
through Playwright's WebDriver BiDi support, set `DRIVE_BROWSER=firefox`,
`DRIVE_BROWSER_CHANNEL=moz-firefox`, `DRIVE_BROWSER_PATH` to the
Firefox executable and `DRIVE_BENCH_PROFILE=temporary` in the subshell.
The requested destination must be available. With no `DRIVE_BENCH_OUTPUT`,
the benchmark uses the origin private file system (OPFS) when available
and falls back to IndexedDB.

Compare the `withSetupMs` medians for the same browser, profile, link
and payload. That timer starts before opening an output database.
`downloadMs` starts after this setup. Both stop when the destinations
close. The test stores blocks of up to 4 MB with strict durability in
IndexedDB and deletes the outputs after verification. See the
[recorded destination study](benchmarks/README.md#browser-save-destinations).

### Export to the browser download manager

Private storage and the user's Downloads folder serve different purposes.
For small user-initiated exports, the [browser example](../../crates/fsync-web/example/exports/browser-download.ts)
reads one file as a Blob or builds one ZIP from a selection. Pass distinct
file names at the space root. The example uses `fflate` for ZIP files.
The SDK itself has no ZIP dependency.

```sh
DRIVE_BENCH_OUTPUT=download ./drive.sh bench-sdk
```

This runs both clients through the browser download manager. The fixture
makes the native save picker unavailable in Drive to exercise its fallback.
It waits for the browser to finish writing and checks each file, including
every ZIP entry. An application cannot rely on that test automation signal.
The example returns after requesting the download. The browser still
controls the prompt, destination and whether the user saves the file.

This example assembles the whole output in memory. It accepts one file
up to 128 MiB or up to 256 files totaling at most 8 MiB for an archive.
Choose smaller limits on memory-constrained devices. Use `space.readTo`
or `space.readManyTo` with writable streams for large transfers.
To measure the example in a single-client run, set `DRIVE_BENCH_OUTPUT`
to `download` on both the build and the benchmark. For the single-file
test, set `DRIVE_BENCH_MB` to sizes within the limit.

### Run each client separately

To use a separate storage installation per client or reuse existing test
inputs, run both clients with the same input directory.

```sh
out=$(mktemp -d)
export DRIVE_BENCH_FILES="$out/input"
export DRIVE_BENCH_NETWORKS=fiber,remote
export DRIVE_BENCH_MB=1,10,100,1000
export DRIVE_BENCH_REPEAT=3
export DRIVE_TRANSFER_BENCH=1 DRIVE_SELECTION_BENCH=1
DRIVE_SDK_BENCH=1 DRIVE_BENCH_REPORT="$out/sdk.jsonl" \
  ./drive.sh test-sdk --grep 'standalone client (files|selection)'
```

The harness generates incompressible inputs and reuses each trial's
files. Keep the input directory and compare the same files and link
profiles on Drive. The separate web server must be built before
measuring the split deployment.

```sh
./drive.sh build
(cd drive && npm run build:admin && npm run build:drive)
cargo build --release --locked -p drive-web
bin="${CARGO_TARGET_DIR:-$PWD/target}/release"
export DRIVE_BIN="$bin/drive" DRIVE_BENCH_WEB_BIN="$bin/drive-web"
export DRIVE_BENCH_REPORT="$out/drive.jsonl"
(cd drive && npm test -- --workers=1 tests/transfer-bench.spec.ts tests/selection-bench.spec.ts)
node drive/tests/benchmark/compare.mjs "$out/drive.jsonl" "$out/sdk.jsonl"
```

The comparison matches storage, deployment, browser profile, link,
payload and trial number. It rejects missing or duplicate trials and mixed
output types within a group. It fails if an SDK median takes over 110%
of Drive's time for an upload, or for a download that both apps saved to
the same kind of destination. Logs without Drive's destination have their
downloads reported without a limit. The text comparison needs only Node. With
the Drive build dependencies installed, add `--html "$out/comparison.html"`
to the same command to build the offline graph from the two logs.

Use absolute paths for a custom `CARGO_TARGET_DIR`. Link profiles are
defined in [the TCP relay](../../drive/tests/benchmark/link.ts).
Bandwidth and delay are shared across the browser connections in
each direction. The relay does not simulate packet loss. For a fast
smoke test choose `local` and `1,10`. The 1 GB `mobile` case takes
roughly 17 minutes **per application and trial**.

`localMs` ends when the first device has saved the write. `uploadMs`
starts at the same action and ends when the second device sees the
file. `downloadMs` measures saving from that second device. It excludes
subsequent content comparisons. Drive's timers also include its interface.
They end when a check every 20 ms finds the file in the list, or every 30 ms
finds the whole streamed download. The SDK's end in application code. This can
hide a small SDK slowdown, mostly in transfers under a second. The SDK
writes each file in a selection to its own destination. Drive saves a ZIP, which the test unpacks to
check every file. Use medians of matching trials and keep the link,
browser, storage profile and deployment constant.

The report records which [save destination](#compare-save-destinations)
the standalone app used. Keep that choice constant between SDK runs.

The `limited` and `narrow` profiles cap uploads at 2 Mbps and downloads
at 3 Mbps respectively. Allow about 80 minutes on `limited` or 50 minutes
on `narrow` per client and trial for a 1 GB round trip. The test timeout
increases with the file size and accounts for both directions.

Both clients can also change the link during a download. Set
`DRIVE_BENCH_SLOWDOWN=1`, `DRIVE_BENCH_NETWORKS=fiber`,
`DRIVE_BENCH_MB=200` and `DRIVE_SELECTION_BENCH=0` for both commands.
After 70 MB the relay switches the existing connections to `narrow`
for 100 seconds, then restores `fiber`. Each result includes the actual
byte offsets at the two transitions. A download that finishes before
the second transition fails this test.

For a PostgreSQL comparison, use a fresh disposable database for each
app and each browser pair. Set `DRIVE_BENCH_DATABASE_FILE` to the absolute
path of the private connection URL file. Choose one network and one of
`DRIVE_TRANSFER_BENCH=1` or `DRIVE_SELECTION_BENCH=1`. A selection starts
a fresh pair each time, so run those with `DRIVE_BENCH_REPEAT=1` and
increment `DRIVE_BENCH_FIRST` to select the next input. Both apps support
`DRIVE_BENCH_DATA_ROOT` for external file storage or `DRIVE_BENCH_S3=1`
with a dedicated [test bucket and prefix](../scale.md). Each result
records the storage backend. To require NFS or use FoundationDB with S3,
follow the [storage selection instructions](../scale.md#measure-drive-in-a-browser).
Keep the input directory across comparisons.

### Measure an attachment in an application database

The [attachment test](../../drive/tests/sdk-data-bench.spec.ts) stores
the same content in two ways. One SQL transaction stores up to 2 MB in
each row. The alternative stores an immutable blob and commits its ID
in SQL. Use this comparison to choose how much of a large attachment
to include in database refreshes.

```sh
out=$(mktemp -d)
DRIVE_SDK_DATA_BENCH=1 DRIVE_BENCH_FILES="$out/input" \
  DRIVE_BENCH_NETWORKS=local,fiber,remote DRIVE_BENCH_MB=1,10,24 \
  DRIVE_BENCH_REPEAT=3 DRIVE_BENCH_REPORT="$out/attachments.jsonl" \
  ./drive.sh test-sdk --grep 'SDK (rows|blob) attachment'
```

The fixture uses a fresh database and two fresh profiles per trial.
`localMs` measures the durable save, `flushedMs` also includes the
sender's flush, and `savedMs` runs through the receiver's refresh and
file save. These intervals overlap. The test checks the saved bytes
after timing. Use the default build with SQLite enabled.
