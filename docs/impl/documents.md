# Collaborative documents

Drive uses a portable Loro 1.x document profile for Draft 0.3 §§6.6–6.8,
8.4 and 13.1. A collaborative document is a distinct node kind. Ordinary
text files keep their byte and file-version semantics.

## Try it in Drive

1. In a writable folder choose **New document**. On a narrow screen, open
   **More upload options → Collaborative document** instead. Enter a
   **Document name** and choose **Create document**.
2. Type a few lines, select a phrase and choose **Bold**. A selection supports
   bold, italic, underline, inline code and highlight. The first three also
   support Ctrl or Cmd with B, I or U. In **Fields and list**, add a field
   such as `location` and a list item. Use the up arrow to reorder items.
3. Open **Document versions**, enter a **Version name** and choose
   **Save version**. Edit the document, then select the saved name to preview
   its contents. **Back to current** closes the preview. **Restore version →
   Confirm restore** applies the old contents as a new shared edit.
4. Pair a second browser through **Devices** and open the same document on
   both. With realtime connected, look for **2 editing** and collaborator
   cursors. Disconnect one browser with its unlocked tab open. Type in
   different places on both devices. Wait for **Offline · Saved locally**
   on the disconnected device, reconnect and let both devices sync.
5. Use **Share → Create view-only link** to try the read-only viewer.
   **Download plain text** in the editor, **Download** in the viewer and
   folder ZIPs export UTF-8 text including the fields and list. The text
   export omits styles and revision history.

To reopen a document while disconnected, choose **Make available offline**
from its file menu before disconnecting, or select its containing folder.
Check **Offline files** for readiness. This keeps the current verified replica
available across ordinary cache eviction. A named version can still need its
own snapshot. See [offline selection and storage limits](offline.md).

## Make a Writer copy

In a signed-in browser, open the document and choose [**Writer copy**](drive/office-writer-copy.png).
Drive saves your pending edits before taking a snapshot. Choose a name
and select **Create copy and edit**. The new .odt file goes into **My drive**,
even if the original is in a shared folder. You can keep editing while the
[full Office suite](office.md) downloads.

The copy keeps text, paragraph breaks, bold, italic, underline, highlight
and inline code styling. Fields and list items appear as text at the end.
The original keeps its collaborators, cursors and named versions.
Edits to the two documents are independent.

## Run two real clients

From the workspace root, run the [executable example](../../crates/fsync-e2e/examples/documents.rs).

```sh
cargo run --locked -p fsync-e2e --example documents
```

The test harness starts a temporary local server and pairs a laptop and phone.
Both clients use the normal SDK and their own local stores. The example checks
that edits made against one revision merge after the phone reconnects, then
checks a named restore on both devices. Expect this output after compilation.

```text
Saved Itinerary: Sunrise 🌅
Phone offline: Sunrise 🌅 at 7
Laptop online: Watch Sunrise 🌅
Both devices: Watch Sunrise 🌅 at 7 (Mount Bonnell)
Restored as a new change: Sunrise 🌅
```

## Rust API

```rust
use fsync_client::{Error, Space, document::{Edit, Style}};

async fn begin(space: &Space) -> Result<(), Error> {
    let doc = space.doc("/Day one/Field notes").await?;
    let displayed = doc.read().await?;
    let next = doc.edit_at(&displayed.frontier, &[
        Edit::Splice { at: 0, delete: 0, insert: "Sunrise 🌅".into() },
        Edit::Format { start: 0, end: 7, style: Style::Bold, enabled: true },
        Edit::Field { key: "location".into(), value: Some("Mount Bonnell".into()) },
        Edit::InsertItem { at: 0, value: "Bring binoculars".into() },
    ]).await?;
    doc.edit_at(&next, &[Edit::Splice { at: 9, delete: 0, insert: "!".into() }]).await?;
    doc.tag("Itinerary").await?;
    doc.node().space().flush().await?;
    assert!(doc.tags().await?.iter().any(|t| t == "Itinerary"));
    println!("{}", doc.at_tag("Itinerary").await?.text());
    Ok(())
}
```

- `Space::doc` opens or creates a path, including missing folders. It can
  cross known mounts. Flush the document's own space after editing.
  `folder.create_document(name)` requires an unused name. `node.document()`
  opens an existing document. `link.document(id)` opens a read-only link
  document. `doc.node()` returns the stable handle for moves, renames and
  metadata within that space. When sharing promotes a document to a child
  space, resolve the path again. Removing a node or an ancestor hides it.
- `read` returns styled runs, a sorted string map, an ordered string list and
  a frontier. Use `text()` to join the runs. Each group of edits is atomic
  and applied in order. Text offsets count Unicode scalar values. For example,
  `"Sunrise 🌅".chars().count()` is 9. Formatting uses a half-open range.
  `Field { value: None, .. }` removes a key. `DeleteItem` removes by index.
- `edit` uses the latest locally visible revision. Use `edit_at` when offsets
  refer to a previously displayed revision. Its returned frontier describes
  the edited base plus this local change. It is safe to pass directly into the
  next keystroke. Call `read` for the merged result, including intervening
  remote edits. An unknown or causally incomplete base fails. Refresh on
  `Event::SpaceUpdated` from `sync.events()` for the matching space.
- Local success means the change is durable on this device. Use `flush` to
  wait for synchronization. A read can require the network when a verified
  document snapshot has never been fetched on this device.

## Ephemeral cursors

Drive sends both ends of a selection, preserving its direction. The focus
is the moving end. Each reader draws the selection only when the plain
text revision matches its own. The peer remains visible while edits merge.
Signed device labels are resolved on the receiving account. A different
account sees a short device identifier. Presence never includes a name.

The encrypted application payload starts with ASCII FDC1. A zero byte
after the tag means viewing. A one byte precedes the first 16 bytes of
SHA-256 of the UTF-8 plain text, then the anchor and focus as big-endian
32-bit Unicode scalar offsets. The separate FMD1 format uses a Markdown
source revision and UTF-16 offsets in rendered text. The client also accepts
legacy four-byte scalar carets in a document. The editor shows at most 24
peers and refreshes every two seconds while visible,
connected to realtime and open for editing. It stops advertising a cursor
when hidden, offline, closed or viewing a named version. Delivery is
best effort. Remote presence expires after six seconds without a refresh.

```rust
let node = doc.node();
let space = node.space();
let cursor = 3_u32;
let queued = space.set_presence(node.id(), Some(cursor.to_be_bytes().to_vec())).await?;
let peers = space.presence(node.id())?;
space.set_presence(node.id(), None).await?;
```

`set_presence` returns `false` when it cannot enqueue a message. The SDK
allows readers to send presence too. `presence` omits the local device.
Read it again after `Event::LiveChanged` for that space. Presence carries
no durable edit, and a remote cursor can refer to an older revision. The
client persists replay counters, never the cursor bytes. See
[encrypted live updates](live.md) for delivery limits and why a device ID
in a presence message is only a hint.

## Merge and verification

The client serializes each read or edit with the space's verified state.
It loads a matching local replica or opens the encrypted snapshot identified
by the verified tree. An unedited document starts empty. Local reads also
replay queued updates in outbox order so changes survive an offline restart.

A frontier maps unsigned 64-bit peer IDs to exclusive Loro counters.
Each peer belongs to one device. A fresh random peer is allocated when
the stored counter cannot be used at the editor's frontier. Each update
must be contiguous, with all dependencies available and all changes owned
by the signing device. A fresh bounded engine evaluates the candidate.
A malformed remote operation emits `Event::FaultyOp` and leaves the document
unchanged while the log advances. Transport, local store and missing key
errors stop verification for retry.

The verified digest uses the `fsync doc state v1` domain over deterministic
CBOR. Its four arrays contain maximal text runs with ordered style codes,
UTF-8 sorted key/value pairs, list values in order, and triples of peer ID,
exclusive counter and owning device sorted by peer ID. This commits to the
visible data and owner-bound vector. A verified fold and the local replica
row commit together. Checkpoint creation snapshots outstanding changes before
signing. A fresh device can recover from that checkpoint after log truncation.

## Named versions and sharing

`tag` stages an independent encrypted snapshot and a metadata operation in
one signed batch. The metadata key is `fsync.document.tag.<name>`. Its value
commits to a frontier and state digest and carries the snapshot reference,
epoch, wrapped file key and source sequence. A later checkpoint can replace
the current snapshot while the tag continues to name its own object.
`at_tag` first verifies the local historical revision if available. Otherwise
it opens the named snapshot and checks both digest and frontier.
`restore` writes the saved visible contents as a new edit. Existing versions
remain available. Duplicate local names are rejected. Concurrent use of a
name follows normal metadata ordering.

A grant without history starts fresh Loro histories from the visible live
documents. Old peers, deleted text and version labels stay out of the new
checkpoint. Devices applying the transition keep a private local archive
of old named versions and hidden document contents when available. Promoting
a document or folder also starts fresh histories. Devices that process the
parent's move retain the prior names and versions locally, even when a
recipient gets the entire history of the new child space. This
archive is device-local and excluded from checkpoints. A newly paired device
cannot reconstruct it solely from the current checkpoint. `tags()` combines
accessible local and shared names in UTF-8 order. A current shared name takes
precedence on collision. The client adds a suffix such as `(before promotion)`
or `(before share 3)` to the older label. Restoring a private version
explicitly shares its visible contents with current members.
See [Document verification and history boundaries](document-checkpoints.md)
for the checkpoint procedure, the grant transition and archive lifetime.

## Stale writes and recovery

The local store keeps the verified image in table 24, the device's next peer
counter in 25, a recovery draft per queued edit in 26, and private historical
images and labels in 28. Enqueuing an edit, reserving its counters and saving
its recovery draft form one local transaction. Each draft records the edit
program, base frontier and digest, epoch, sequence and a full copy of the
resulting visible content. Offline storage therefore grows with both document
size and the number of pending edit groups.

A queued copy has no draft. Its batch creates the document and contains the
whole fresh history, so it stays readable, editable and available for named
versions while it waits, including when a grant without history arrives first.

When an unsigned edit predates the retained log, the client validates the
old base against the checkpoint before regenerating the update. A later
queued edit or tag can refer to the original operation IDs, so the client
preserves them when required and checks the regenerated result. Otherwise
it can allocate a new peer. A signed batch keeps its identity until the
server gives a definitive response.

The SDK marks a draft `document_conflict` if a dependency disappeared,
the target was removed or the update belongs to an older history. A queued
snapshot or tag cannot carry a pre-grant history across that boundary.
If a signed batch arrives after a concurrent promotion or its merged image
exceeds a document limit, the server can accept the batch even though the
edit is missing from the live tree. Verification reports `write_conflict`
through `Event::WriteBlocked` and preserves the local draft or staged file.
The signed device counter stays consumed.

Both kinds of conflict stay in the pending list for recovery. Retrying blocked
writes skips them. Reads show the current document and new edits, uploads and
checkpoints can proceed while the conflict waits. `Space::flush` still reports
an error while a blocked item remains in that space.
Use **Sync details → Export** for a blocked edit. The JSON includes runs,
fields, list and frontier. In Rust, save a visible conflict copy before
discarding anything.

```rust
let draft = sync.pending_document(space.id(), intent).await?;
let copy = recovery_folder.create_document("Conflict copy").await?;
copy.edit(&draft.copy_edits()).await?;
```

Choose a writable destination and confirm the copy
was saved, then use `sync.discard_pending_write(space.id(), intent).await?` for
the blocked intent. A pending named snapshot has no standalone edit draft.

## Limits and checks

The current profile is for notes and other bounded documents. It retains
the current Loro history in full. These limits are the same on every device
and are the only ones that decide whether a signed update is valid.

| Limit | Value |
|---|---|
| One update, and the canonical visible state | 512 KiB each |
| Snapshot with the whole history, in portable form | 4,000,000 bytes |
| Peers, changes, operations | 4,096, 100,000 and 8 million |
| Text runs, fields, list items | 16,384 each |
| Portable cost of an update, and of the history before it | 100,663,296 units (96 × 1,048,576) each |

**Portable cost.** Loro run-length encodes operations, so a short update can
expand to a great many of them. The [cost scan](../../crates/fsync-document/src/cost.rs)
reads the encoded columns before the engine does and adds a fixed amount for
each change, operation, key, value and dependency. One unit is about one byte of
the memory Loro 1.21.2 estimates for the history on a 32-bit host. An update is
rejected as too large when its own cost or that of the history before it passes
the limit. This happens on every device alike, without loading the update, and
the log continues with the next operation. Typing and deleting one character at
a time costs about 90 units per character, so the limit leaves room for roughly
a million such edits. The snapshot size usually ends a history first.

The two costs are not added together. The last change of a document can
therefore take its history over the limit, to at most twice as much. Such a
document opens and can be read or copied, but accepts no further changes.

Each operation of another author on which a change depends costs 128 units
once, and each dependency 4 more. The first covers the node that it adds to the
causal graph. Without it, an update of 120 KB could take more than 20 MB of
memory and hardly cost anything.

**Portable form.** Loro lists the dependencies of a change, and the entries of a
map nested in a value, in the order of a hash map. That order differs between
hosts, and it changes the length of the encoding. Before a history is measured
and stored, both are sorted, by peer ID and by key, and the tables of peers and
keys are numbered again to match. The result is an ordinary Loro update with the
same changes, which any build can read. Equal histories have equal bytes on
every device, so the size limit is exact and needs no margin. The bytes of
signed updates never change.

**Local failures.** Loro has a separate memory budget of 512 MiB per engine,
inside the process. It estimates memory from the size of its own types, so one
history needs up to 1.8 times as much on a 64-bit host as its cost in units. The
cost limit keeps every valid history below 85% of the budget, where the engine
would begin to reorganize its history. Reaching the budget anyway, running out
of randomness, a panic in the engine or an unreadable export says nothing about
the update. Verification then stops with an error, keeps the last verified state
and can be retried. WebAssembly cannot recover from a panic and ends instead.

### Compatibility with earlier builds

`fsync_document::RULES` numbers everything in this section that can change a
verdict. A change of the engine version, a limit or a check has to raise it, so
that devices [replay what they stored](document-checkpoints.md#after-an-upgrade).
A test compares a set of verdicts with recorded ones and fails otherwise. It
cannot cover every update, so raise the number when in doubt.

The engine version stays at 1 and no signed bytes change. A new version could
not settle updates on which clients already disagreed. Update every device
before writing documents close to the limits.

| Earlier build | Difference |
|---|---|
| 96 MiB engine budget, where reaching it was an invalid update | Everything it could load fits the new cost budget. That includes the last update it accepted before a document closed. Encoded size is a separate limit. Native builds reached the budget at 55–100% of the cost at which browsers did, and new builds follow the browsers. |
| 512 MiB engine budget without a cost limit | It accepts updates over the cost limit, which are now rejected. Ordinary editing does not produce them. If a checkpoint already contains such a history, it can still be read and copied, and a grant without history restarts it. New edits to it are rejected. |
| Cost limit with a margin for the order of dependencies | It added up to 16 bytes for each dependency of a change that follows several authors. With ten authors who edit at the same time, it rejected every change from about 25,000 on, far below the real size limit. It also added the cost of an update to that of its history. New builds accept both. |
| Any | For changes that follow several authors, the order of dependencies affects how well their counters compress. With a long history the difference can reach many kilobytes. A snapshot can cross the 4,000,000-byte limit in either direction. Earlier builds could also disagree on size. |

- An update that every earlier build rejected can now be valid. The 96 MiB budget
  applied to the sum of update and history until the history alone took 85% of
  it, and to the update almost alone from there on. New builds always use the
  second rule. The cost rule alone preserves earlier approvals but can reverse rejections. This needs
  a history and an update that cost more than 100 million units together.
- Earlier native builds recorded an update as invalid when the engine panicked
  on it, while browsers stopped. Both now stop, so an update that triggers an
  engine defect blocks its space until a build with a fix is installed.
- Snapshots of earlier builds can be up to 128 KiB longer than the size limit.
  They still open. The next change stores them in portable form.
- Encodings that only a modified writer produces are judged as the engine judges
  them. That includes a reserved bit in operation tags and an unused table of
  tree positions. The one difference is a table that would expand to more than
  the cost limit in bytes, which is too large.
- An upgrade [replays the retained log](document-checkpoints.md#after-an-upgrade)
  with the new rules. If the devices already disagree in their base
  checkpoints, they need a common checkpoint to agree on those older edits.
- Loading a history near the cost limit takes well over 100 MiB on a 64-bit
  host, and up to about 370 MiB if its last change took it over the limit. An
  edit of an older revision holds two engines.
- Copying a document into a new space keeps the exact update limit. It can
  fail with a limit error when one field or list item nearly fills an update.
  The source is unchanged. A history break allows for this case.

Tag names including the prefix fit in 255 bytes. Individual encoded metadata
values fit in 16 KiB and the full node record in 64 KiB, so large vectors can
reduce the number of tags.
The server's batch size limits also apply.

```sh
cargo test --locked -p fsync-document
cargo test --locked -p fsync-client --lib -- document:: live::
cargo test --locked -p fsync-e2e --test e2e -- documents:: document_grants:: live::
./drive.sh test documents.spec.ts offline.spec.ts
```
