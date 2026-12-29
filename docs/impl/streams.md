# Application streams and immutable blobs

The [browser and Rust transfer guide](transfers.md) covers incremental
uploads and verified downloads for application attachments.

Draft 0.3 §13.4 exposes the signed log, named event streams, local reducers
and encrypted, content-addressed storage. These Rust APIs work in the native
and browser clients. The Drive database demo uses named streams. There is no
server-side application code or event schema registry.

## Try it in Drive

Open the account menu and choose **Developer tools** in the desired space.

1. **Event log** lists locally verified batches. Expand a row to see its
   hash, author, device, device sequence and operation kinds. **Load more
   batches** follows the retained log. Earlier batches may have been pruned.
2. In **Mosaic**, choose **Try sunset → Save mosaic**. Open the same space
   on a paired device and paint different squares in each browser. Each save
   appends the changed pixels. The [local reducer](../../crates/fsync-web/src/drive/developer.rs)
   applies them in stream order, so the later entry wins on a shared pixel.
3. In **Blobs**, choose **Upload blob**. Compare the manifest ID on the
   second device and download the bytes there. The object has no file-tree
   entry. Read the [sharing rules](#immutable-blob-catalogue) before uploading
   anything private.

For a structured example, **App data** opens the [SQLite adapter](sqlite.md).
Each database version has its own event stream. An optional encrypted
catalogue lets other members discover schema proposals for review.

## Append and read

```rust
let log = space.stream("org.example.board", 1)?;
let event_id = log.append(b"post").await?;
let reader = log.reader().await?;
let page = reader.read(0, 32).await?;
let verified = reader.verified();
space.flush().await?;
```

- A name is case-sensitive UTF-8, 1–192 bytes without NUL. A nonzero
  `u32` version identifies a separate stream. The client reserves
  `fsync.blobs` for the immutable catalogue.
- `append` durably queues one event. The returned random 16-byte ID is stable
  through retries. Scope it by device. Each event occupies a single signed
  batch. The verified fold checks the account, device, stream, fragment order
  and count, and the optional object reference before writing any event row.
- `EventLog::reader()` freezes both the verified tree and its provisional
  changes. `StreamReader::read(after, limit)` returns complete entries strictly
  after a space log position. Limits are 1–64. A page can be shorter to keep
  returned event payloads within 64 MiB. Continue until empty, advancing to
  the last returned `Entry.seq`. Gaps for unrelated operations are normal.
  Only persist verified positions. A pending entry may move on reconnect.
- An `Entry` exposes `account`, `device`, `id`, `seq`, `pending`, `through` and
  `data`. Treat the bytes as untrusted application input.
  `EventLog::subscribe()` subscribes to the client's event bus. Filter
  notifications for the space and open a new reader after changes.
- `Space::register_type(name, version, reducer)` returns a local projection.
  Its `state()` replays an immutable reader with the supplied deterministic
  reducer. `EventLog::compact(through, state)` sends a complete replacement
  of a nonempty, already verified prefix. The reducer must initialize its
  state when `through != 0`. A replacement removes only the covered rows in
  its own stream, version and sharing period. Concurrent or later events
  survive. When reading the logical state, `StreamReader::replay` selects the
  greatest covered prefix, breaking ties by publication sequence. It visits
  that snapshot followed by ordinary events above its covered position,
  including concurrent changes that arrived before snapshot publication.
  Older periods remain available via `read` to authorized members. A
  snapshot can deliberately represent a new baseline at a grant boundary.
  The client does not check what a snapshot was computed from. Compute it from
  entries that every member can read, or refuse to compact when
  `StreamReader::history_generation()` is not zero.
- `Space::log().append(name, version, data)` uses the same outbox.
  `Space::log().read(after, limit)` returns the locally retained signed
  batches across all operation kinds. `LogPage.base` is the retained log
  floor. The page starts strictly after `max(after, base)`. `through` is
  the highest locally verified sequence. Pass `next` as the next cursor
  until it reaches `through`. If a saved cursor is below `base`, rebuild
  the application state from its stream. `Log::open(record, index)` opens
  one envelope. A verified batch can still contain a malformed operation.
  Apply the engine and application rules before accepting it.

## Sharing history and recovery

A sharing period starts at an epoch that grants membership without history.
Its floor is the last log position before the grant. Ordinary epoch rotations
stay in the same period. Current and historical periods are opened using the
existing keyring and its authorized history bridges. A member lacking the
prior bridge cannot read earlier entries. A member who retains the bridge
can read them on a freshly enrolled device, including after the raw log
expires. Compaction and retention still apply.

```rust
let reader = log.reader().await?;
let floor = reader.history_floor();
let generation = reader.history_generation();
let visible_to_new_members = reader.read(floor, 16).await?;
let guarded = reader.guarded();
guarded.append(b"change prepared from this reader").await?;
```

- `history_floor() -> u64` returns the latest grant anchor for **all** readers,
  even those with old keys. `history_generation() -> u32` returns that grant's
  epoch. Both start at zero. Two grants can have the same floor.
- `generation_at(seq) -> Option<u32>` maps a position to its authorized
  sharing period. It returns the current generation for local provisional
  positions and `None` outside the reader or beyond its history access. The
  method describes coverage. The result alone does not prove that this
  stream has an entry there.
- Prefer `reader.guarded()` for state-dependent changes and catalogue entries.
  It binds writes to the exact generation and floor observed before any
  intervening work. `log.guarded(floor)` captures the generation at the time
  of that call and additionally checks the supplied floor. A stale local
  write returns `InvalidArgument("history_changed")`. A queued change made
  stale by a later grant is blocked before it can be signed for the new
  period. Upload and retry paths recheck the guard. An uncertain previous
  append retains its original signed bytes for reconciliation.
- Blocked `history_changed` drafts stay in `Space::pending()` and
  `Sync::pending_writes()`. They are excluded from the active projection
  and do not hold up later edits. Retrying cannot publish them.
- Ordinary unguarded writes are first published under the current epoch
  when connectivity returns. They can become visible to newly added members.
  An application that needs to share current state without disclosing its
  history must explicitly publish a sanitized baseline and current catalogue.
  The generic API cannot infer which application bytes are safe to reissue.

### Inspect a withheld draft

`StreamReader::blocked()` lists this stream’s guarded local drafts from
earlier sharing periods in queue order. It records the intent, event ID,
device, generation and staging time without fetching large bodies. Neither
`read` nor `replay` includes these drafts.

```rust
let reader = log.reader().await?;
for draft in reader.blocked() {
    let entry = reader.blocked_entry(draft).await?;
    println!("Local draft {} has {} bytes", draft.intent, entry.data.len());
}
```

`blocked_entry` checks that the local draft still matches the selected
device and event ID. Its provisional sequence is local to the blocked list.
Never save it as a log cursor. If you already know the intent, use
`EventLog::pending_entry(intent)` or `Sync::pending_stream_entry(space_id, intent)`.
`Sync::export_pending_files` and `Sync::stream_pending_files` export raw
event bytes as `unsynced-change.bin` or an uploaded immutable blob as
`unsynced-blob.bin`. Recovery neither consumes nor publishes a write. Save
dependent drafts before discarding earlier ones.

For SQLite in Drive, choose **Review drafts** or open **Conflicts**. In
**Private drafts**, select the saved edit and use **Inspect private draft**
to query it locally. **Export draft SQLite** and **Export raw change** both
produce unencrypted downloads. Discard recovered writes in **Sync details**.

## Checkpoints and large events

The authenticated tree stores the original encrypted operation envelopes.
A domain-separated keyed index covers space, sharing epoch, stream version
and name. The checkpoint does not expose the raw name, application data,
actor fields, entry ID, or serialized object descriptor to someone lacking
the period keys. It exposes grouping by opaque index, positions, fragment
counts, covered positions, ciphertext lengths and manifest references for
garbage collection. A plaintext provisional index exists only in the local
working tree. Checkpointing rejects the plaintext journal used by older
unreleased builds. No automatic conversion is provided for those drafts.

The per-entry limit is `streams::MAX_ENTRY_BYTES` (64 MiB) for append and
compact. Small payloads use up to 64 fragments of 15 KiB within the server's
batch limit. Larger payloads use a hidden encrypted object and one signed
batch containing a marker and snapshot. A fresh deduplication key isolates
its chunks from later events and ordinary file uploads. The manifest
contains the data-chunk keys and is protected by a fresh file key. Readers
check descriptor identity, file key, manifest, media type, byte count and
chunk integrity. Snapshots are resolved lazily during replay. Hidden objects
are excluded from file listings, blob listings and grant rewraps.

## Offline selection and pruning

```rust
let log = space.stream("org.example.board", 1)?;
let schema = space.stream("org.example.schema", 1)?;
let saved = log.pin_with(&[schema]).await?;
if saved.state != fsync_client::PinState::Ready {
    sync.refresh_pins().await?;
}
let current = log.pin_status();
let selections = sync.stream_pins()?;
let (used, limit) = sync.pin_usage();
```

Use `log.pin(true).await?` for just one stream. `pin_with` adds up to 31
dependencies from the same client and space. Repeating either operation
replaces the primary’s dependency list. `log.pin(false).await?` releases
that selection. Independent pins on dependencies survive. Only direct
selections appear in `Sync::stream_pins`.

The client captures the streams from one tree revision. It retains the
encrypted checkpoint pages needed to find their entries and the sealed
objects carrying large event bodies. Inline changes can already be in the
durable local overlay. `StreamPin.events` and `bytes` cover the retained
entries in the selection, including related streams. `Sync::pin_usage`
reports the shared, deduplicated [offline budget](offline.md). A pin does
not follow blob IDs inside application bytes.

The raw batch log can expire while event rows remain in a checkpoint.
A pin tracks the accessible entries as the stream changes. Application
compaction can replace an earlier prefix and a later refresh can release
the corresponding local containers. Neither log pruning nor compaction
guarantees erasure of earlier ciphertext.

## Replaceable previews

Use a derivative for data the app can regenerate from a file. A slot is
local to its file. Slot 0 and slot 1 each hold one replaceable object per
version. Publishing discloses the association with the opaque source version
to the host. A missing preview is a cache miss.

```rust
let preview = space.derivative_stream(node, 0)?;
let reader = preview.reader().await?;
reader.replace_derivative(node, version, 0, &encoded).await?;
```

Include the version ID in the application's payload. When reading with
`latest(max_bytes)`, check both that ID and the entry's signed author
against the current file before displaying the result. Retention and
permanent deletion release these objects with the source version. The
encrypted index is checkpointed without keeping a second durable reference
to the object. See [the wire contract](../../PROTOCOL.md#87-replaceable-file-derivatives).

## Immutable blob catalogue

```rust
let objects = space.blobs();
let reference = objects.put(
    "sample", fsync_client::PutSource::Bytes(b"abcdef".to_vec()),
    "application/octet-stream",
).await?;
let stored = reference.to_bytes();
let part = objects.get(&reference, Some((1, 4))).await?.read_to_end().await?;
assert_eq!(part, b"bcd");
```

- `BlobRef::from_bytes` parses a private descriptor. `id()` is the sealed
  root manifest ID. `get` and `get_by_id` return a verified read stream
  over the whole blob or a clamped half-open byte range.
- Immutable blobs are live objects, like current file heads. A history-free
  grant reissues the catalogue with fresh key wraps for the same manifests.
  The new member can read their labels, media types and contents. Keep
  historical application data in event streams if it needs to stay private.
- `list()` deduplicates by manifest ID in first-seen order and keeps the
  newest authorized descriptor. Signing refreshes a blob staged under an
  earlier epoch. The fold validates the signed snapshot and uses its file
  key for an older staging wrap. An application record containing an older
  descriptor can still be opened by matching a current catalogue entry on
  space, manifest, edges, size, label and media type. An unrelated space,
  malformed descriptor or conflicting immutable object is rejected.

## Verification

```sh
cargo test --locked -p fsync-client --lib -- streams:: pins::
cargo test --locked -p fsync-tree --lib -- journal::
cargo test --locked -p fsync-e2e --test e2e -- streams:: sqlite::current_only_invite sqlite::pinned_database
./drive.sh test developer.spec.ts sqlite.spec.ts
```

The tests inspect decrypted checkpoint rows, reject forged or incomplete
batches, exercise consecutive grants with an identical anchor, reconnect
offline writers and recover blocked drafts. They also read a 40 MiB plus
17 byte event and replacement snapshot after checkpoint bootstrap, log
expiration and server maintenance.
