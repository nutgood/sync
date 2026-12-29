# Offline files and databases in Drive

Sign in while connected and keep the unlocked tab open. **Offline files**
shows what this browser has selected and how much of its shared storage
budget is in use. A saved copy survives ordinary cache eviction and an
online sign-in in the same profile. Loading Drive again or signing back in
requires a connection. Clearing site data, browser storage eviction or losing
the device can remove the whole replica, including unsent edits.

## Try it in Drive

- **Files and documents.** Choose **Make available offline** from the file,
  collaborative document or folder menu. A green check means the selection
  matches the current local replica. An amber cloud signals an update issue.
  Choose **Keep offline separately** on a child to keep it after removing
  the folder selection. **Save My drive offline** covers the home file tree.
  Saving runs beside other work. Choose **Cancel** in the transfer panel, or
  **Cancel offline copy** in the item's menu, to stop a first save.
  Select nested shares and databases separately.
- **SQLite.** Open **App data** in the space that holds the database. Open
  the version you want and choose **Keep database offline** in the toolbar,
  or **Schema → Keep offline**. Wait for **Available offline**. The Schema
  tab shows the retained event count and logical data size. An update failure
  can leave an older copy in storage. Reconnect or free space as needed,
  then use **Retry offline copy**.
- **Reopen.** Disconnect and open **Offline files**. Under **Databases**,
  choose the name, version and space. Drive opens the bundled trip planner
  directly. For a custom schema, review the SQL and choose **Review merge
  rules → Open database** only if you trust it. If several definitions share
  a name and version, check the fingerprint before choosing one. Try a
  query under **SQL**. **Export SQLite** writes an unencrypted file.
- **Remove.** Use **Remove offline copy** on a file selection or **Remove
  offline database** on a database. Removing a selection releases storage
  held only for that selection. It leaves server data, other selections,
  ordinary cache entries and local pending writes alone.

## Files, folders and documents in Rust

Here `drive` is the home `Space` and the path already exists in that space.
Selecting the map separately keeps it offline after removing the folder pin.

```rust
let trip = drive.pin("/Travel plans", true).await?.unwrap();
let node = drive.node("/Travel plans/Map.jpg").await?.unwrap();
let status = node.pin_status();
let direct = node.pin(true).await?;
let copies = sync.pins()?;
let (bytes, limit) = sync.pin_usage();
drive.pin_node(trip.node, false).await?;
sync.refresh_pins().await?;
```

`Space::pin(path, offline)` resolves an existing path, including mounts.
`"/"` selects the space root. `Space::pin_node(id, offline)` works within
one space. Passing `false` to the ID variant needs no tree read. `Node::pin`
uses the same operation. `Sync::pins` lists direct node selections.
`Sync::pin_status` and `Node::pin_status` distinguish direct from inherited
coverage.

A folder follows stable IDs across renames and moves in the space. Refresh
includes new files and drops departed children and trashed selections.
When sharing promotes a selected node into a child space, refresh moves the
direct selection and any separately selected descendants to the child.
The previous index remains until the replacement is durable. The client
also retains lookup pages along the original mount path while it can still
resolve that path. Folder traversal stops at other mounts. `PinInfo.skipped`
counts nested mounts and unsupported kinds.

A file selection protects the current winning head. Earlier versions and
conflicting heads remain on-demand reads. `PinInfo.documents` counts
[collaborative documents](documents.md). A cold pin opens and verifies the
current document snapshot. Local table 24 keeps the verified replica outside
ordinary file eviction. Unpinning releases its budget allocation, while
the replica remains available for log verification and editing. A current
document pin makes no promise about separate named snapshots, private
versions from earlier sharing periods or deleted history.

## Streams and SQLite in Rust

```rust
let notes = space.stream("org.example.notes", 3)?;
let schema = space.stream("org.example.schema", 1)?;
let selection = notes.pin_with(&[schema]).await?;
let current = notes.pin_status();
let applications = sync.stream_pins()?;
notes.pin(false).await?;
```

`EventLog::pin(true)` selects one versioned stream. `pin_with` captures
the primary and up to 31 dependent streams from the same space and client
at one local revision. Each call replaces the dependencies for this primary.
Separate direct pins on dependencies remain independent. `pin_status`
reports only a direct selection. `Sync::stream_pins` lists the primaries.

[SQLite](sqlite.md) uses `db.pin(true).await?` to select this database
version together with the space’s encrypted schema catalogue. Use
`db.pin_status()` to check readiness and `db.pin(false).await?` to remove it.
Other schema versions need their own selections. Pinning neither publishes
a schema nor grants access. For discovery in Drive, the schema must already
be in the catalogue.

A stream selection covers accessible retained events, including the sealed
objects that carry large event bodies and checkpoint pages needed to read
them. It does not interpret blob references embedded in application bytes.
A pin tracks the local stream as it changes. Raw log pruning can leave the
stream intact in a checkpoint, but a pin does not preserve events removed by
[application compaction](streams.md) or grant access to private history.

## Refresh and failure handling

`Ready` means current against this device’s replica. New changes can put a
selection into `Refreshing`. A failed refresh reports `StorageFull` for a
local store quota error, `TooLarge` for budget or index limits, or
`Unavailable` for other failures. Counts reflect the last successful capture.
A failed initial capture never appears as a selection. On replacement failure
the previous index stays intact. A read of a new head can still require a
connection.

A refresh walks the whole selection and opens every new file manifest before
it reads any content, so an oversized selection stops without downloading
its files. After a failed refresh the client keeps the containers it already
verified, within the pin limit across all selections, and the next attempt
continues from there. They are released on success, removal, a full store or
`TooLarge`, and swept at startup.

The first download of a new selection keeps its verified containers for an
hour if the connection or the server failed, so calling `pin` again continues
from there. Nothing lists such a selection, and it is not retried on its own.
Removing it, any other error, a restart or a device that needs the space
releases them. Within one attempt, each group of reads is asked for once more,
in smaller groups, if the connection drops after some of the download arrived.

Background refreshes wait 30 seconds after a failure and double that up to
30 minutes while attempts add nothing. A changed space or a new connection
shortens the wait to 30 seconds. `TooLarge` waits for a change in the space,
or for another selection to release some of the budget. `refresh_pins` always
tries at once.

Downloads run outside the lock that guards the local index. Removing a
selection cancels its download without waiting for the network, and a call
that was still adding it returns `Error::PinCancelled`. Selections that
download at the same time are checked against the shared limit again before
each one is committed.

`Sync::run` updates copies alongside ordinary sync. `Sync::flush` makes a
best-effort pass after settling writes. `Sync::refresh_pins` retries changed
selections and reports the first refresh failure. `Event::PinsChanged`
signals changes. Once the client knows membership has ended it stops listing
the selections. Reconciliation releases their protected storage. Remote
revocation cannot erase data already downloaded.

A cached or pinned container that no longer matches its ID is deleted when
a read finds it, and fetched and verified again once. If it was pinned, the
selections that need it report `Unavailable` until a refresh stores it again.
Offline, that read returns `Offline`. The same applies if the store cannot
read or decrypt a container. Since that can pass, a pinned one is replaced
only when a verified copy is at hand. A checkpoint page that is damaged or
unreadable is replaced from the cache or the server in the same way. Pending
uploads, and pages that wait for upload, are never discarded, even if they are
damaged, since they can be the only copy of a write.

When the store is full, the client evicts ordinary cache entries and tries the
write once more. This covers offline copies, staged uploads and every local
commit. Queued writes and finished offline copies are never evicted. If there
is still no room, a new selection fails with `StorageFull`, while `Sync::run`
pauses, sets `Status.storage_full` and retries with backoff. Local edits that
were already saved stay queued.

## What counts toward the limit

The default `SyncPolicy.pin_limit_bytes` is 1 GiB, separate from the ordinary
cache limit. `Sync::pin_usage()` returns the used bytes and configured limit
for node and stream selections together.

- The meter counts distinct protected ciphertext containers, including
  manifests, data chunks and tree pages, plus each selected verified document
  replica’s encoded size once. Overlapping selections can share those bytes.
- Each selection also has a logical size ceiling equal to the configured
  limit. `PinInfo.bytes` counts plaintext file sizes and serialized documents.
  `StreamPin.bytes` counts event payloads across the primary and dependencies.
  Inline events may already live in durable local state. Adding the logical
  sizes will generally give a different result from the storage meter.
- The shared index allows up to 10,000 entries and 32,768 container
  references. A stream selection counts as one entry. Overlapping node
  selections count their index entries separately. Objects that require
  sub-manifests cannot be pinned.
- The meter excludes the ordinary cache, local index, storage encryption
  overhead, private document archives, outbox and temporary space used during
  replacement. A device can run out of space before reaching the configured
  limit.

The [pin manager](../../crates/fsync-client/src/pins.rs) stages verified
containers and switches the index in local table 32 in one commit. Native
hosts use `blobs/o`. Drive uses blob kind 4 in its encrypted IndexedDB
replica. Startup checks for missing protected blobs, marks incomplete
selections for repair and sweeps orphaned containers. Pin settings stay on
the device. Fetching missing pages and objects still creates network requests.

## Verification

Run from the workspace root.

```sh
cargo test --locked -p fsync-client --lib -- pins:: repair_tests:: document::verification_tests
cargo test --locked -p fsync-client-native blob_layout
cargo test --locked -p fsync-e2e --test e2e -- pins:: sqlite::pinned_database
./drive.sh test offline.spec.ts offline-saves.spec.ts sqlite.spec.ts
```

The [native database test](../../crates/fsync-e2e/tests/e2e/sqlite.rs)
bootstraps a new device after log pruning, applies a remote edit, clears the
ordinary cache and reopens the catalogue and database offline. It checks the
BLOB bytes and queues an edit before reconnecting. The
[browser test](../../drive/tests/sqlite.spec.ts) signs out, clears the ordinary
cache, signs in online and disconnects. It reviews a custom schema, queries a
1.5 MiB recording, compares SQLite exports byte for byte and removes the
selection without a chunk read.
