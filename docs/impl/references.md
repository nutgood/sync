# One photo in two albums

A photo has one current title, one file and two captions. Alice sees both
Family and Vacation, Bob sees only Family and Charlie sees only Vacation.
Removing the Family link takes the photo out of Bob's library. Alice can
still open it through Vacation. Deleting the source removes it for everyone
with one signed operation.

Run the [Rust and SQLite example](../../crates/fsync-e2e/examples/albums.rs)
from the repository root.

```sh
cargo run --locked -p fsync-e2e --example albums
```

The example starts an isolated server, creates four accounts, writes to
SQLite offline, closes and reopens the database and checks what each reader
can see. It ends with a restored owner-only copy and a rejected stale link.
It uses short records so you can follow the revisions. The
[file tests](../../crates/fsync-e2e/tests/e2e/references.rs) also exercise
byte ranges and changes of access during a read.

### Replay the reader views

Build the [offline report](benchmarks/README.md) and select **Albums →
Sharing**. Step through all eight changes. **Empty album** means the
reader can still see the collection after the photo is gone. **No access**
in an album column means that collection is absent from the reader’s
current view. A reader can keep a photo through a different collection.

To regenerate the [24 observations](benchmarks/reference-example.csv),
choose an unused path for the export. These rows come from queries on
each reader’s local database after synchronization. The test compares
them with the checked-in CSV, including the removal after reconnect.

```sh
cargo run --locked -p fsync-e2e --example albums -- --csv views.csv
cargo test --locked -p fsync-e2e --example albums
```

## Decide what to disclose

Use ordinary [SQLite replication](sqlite.md) for private tables or when all
the readers can see every joined row. Use `shared-refs/1` when different
groups need the same underlying object. The Rust SDK and server implement
this optional extension. The example is an application using the SDK.
Enabling it does not convert Drive folders or existing databases.

| Choice | Who can learn what |
| --- | --- |
| Encrypted source and audiences | The service sees the owner, memberships, opaque identities, link graph, activity, sizes and any approved public integers. Readers with keys can open the current payload through a live grant. |
| Plaintext source and audiences | The operator can also read the stored payload and attributes. API authorization and signed changes still apply. |
| Index only | The service can index the link. Owners can query it. It gives no reader access. |
| Read current | All **current and future members** of that album's space can read the current object through the link. They can also read the album attributes once keys are available. This grants no right to change the source. |

One owner, instance, namespace and confidentiality mode cover a library.
The source is a dedicated owner-controlled space. Each album binds a single
audience space. Choose that space deliberately. Changing the label does
not change the audience. Keep private notes, locations, faces and other
sensitive fields out of shared descriptors. A recipient can keep a copy.
Revoking service or withdrawing a policy cannot erase past disclosures,
including observations of the graph.

Aliases are random 128-bit IDs scoped to the library. Never use paths, public
hashes of the bytes or email addresses for them. An audience that can read
two albums can recognize an object that occurs in both. In an encrypted
library the operator can still infer which objects are popular and correlate
users and updates.

## Enable only the features you need

An installation with both flags unset keeps its existing behavior. The
operator enables the protocol. The owner then explicitly approves a
particular migration, declaration and audience assignments.

| Operator setting | Compose environment | Helm value |
| --- | --- | --- |
| Disabled | Leave both flags unset | `spaces.sharedReferences=disabled` |
| Owner indexes | `FSYNC_SHARED_REFS=true` | `spaces.sharedReferences=index` |
| Allow current-read grants too | Set `FSYNC_SHARED_REFS=true` and `FSYNC_SHARED_REF_GRANTS=true` | `spaces.sharedReferences=grants` |

Use the same setting on every API replica and worker. Check discovery
before enrollment. Clients must understand the signed minimum version, the
approved confidentiality mode and the exact declaration. An unsupported
extension is an error. Never substitute a whole-space copy. Keep access to
an enabled library available until clients have reconciled pending work.
Switching the flags off does not remove journal entries or undo disclosure.

## Bind an existing SQLite app

The [adapter](../../crates/fsync-sqlite/src/references/mod.rs) targets three
related tables. `Tables` maps their names. The selected columns, types and
foreign keys follow [SCHEMA](../../crates/fsync-sqlite/src/references/plan.rs).
Application IDs are stable, nonempty BLOBs up to 1,024 bytes. A local map
assigns the public aliases.

| Local row | Shared meaning |
| --- | --- |
| `assets(id, title, revision)` | One descriptor per asset. The application's revision BLOB can be an application version tag. |
| `albums(id, name)` | An album label and its approved audience. Empty albums remain visible. |
| `album_assets(album_id, asset_id, position, caption)` | An association with album-specific attributes. Both foreign keys cascade on delete. |

The adapter keeps position and caption in the protected attribute body and
requires a declaration with no public fields. Applications with other record
shapes or public comparisons can use the lower-level library API below.
Ordinary SQLite CRDT tables use the regular adapter. Keep them in a
separate database from a bound projection.

1. Back up the database. Run `Plan::inspect` with the table mapping, selected
   access and one audience per album, including empty albums. Show
   `counts()`, the proposed audiences, the confidentiality choice and the
   consequences of future membership to the owner. Save `Plan::save()`
   privately until setup is complete. The random salt is part of that plan.
2. After approval, create the source library with `Approval` containing the
   plan digest, confidentiality and retention window. Declare the matching
   relation. Use `Binding::publisher` to install the verified plan. It checks
   the snapshot again in the installation transaction. A changed selection
   needs another review. After interruption use `Plan::restore` and recover
   the enrollment instead of creating another identity.
3. Route application writes through `Binding::transaction`. The local write
   and outgoing draft commit together. Assign an intended space to a new
   album with `bind_audience`. Use `flush` in bounded batches. Handle
   conflicts before assuming a batch has published. After a local restart,
   `Binding::resume` opens the existing outbox. A second owner device uses
   `Binding::replica` on empty tables after refreshing its journal.
4. Deliver the trusted `Scope`, signed declaration and expected audience IDs
   to each reader through the application's authenticated invitation path.
   `Binding::reader` starts on empty tables. Call `follow` until a page
   completes the view. The publisher uses `checkpoint` to sign coverage.
   Inspect `status().verified` before relying on completeness. Writing or
   discarding a draft clears it. It returns after the next `follow` once no
   drafts remain.
5. Show `pending`, `deliveries`, `preparing` and `conflicts` separately.
   An accepted edit can still be waiting for a publisher. Display rejected
   `drafts` to their author. Use `retry` after reviewing the conflict or
   `discard_drafts` for the exact drafts the author chooses to drop.
   `Conflict::Audience` means a new album has no space, or its space was
   deleted before the album was published. Call `bind_audience` again.
6. A contributor's app can sign a caption in another format, or bytes that
   do not decrypt. The link stays, with a NULL position and caption. List
   these with `invalid_links`. Set a new caption to replace the old bytes,
   or delete the link. If the bytes open but use another format, moving
   the link alone raises `Conflict::Changed` to preserve the original.
   With the object API, check `malformed` on a link, or `malformed_link` as the
   owner.

Deleting a source row captures one tombstone even when SQLite cascades
through many joins. Losing a reader's final grant drops local results
without deleting the source. Reader and publisher projections never export
an incoming change as a new local edit.

Use one handle per file. Other connections bypass the adapter. The working
database and saved plan are **local plaintext**. Protect both as application
data. Do not replicate a bound image or its outbox in a space-wide stream.
The ordinary adapter refuses reserved reference tables.

## Use the object API directly

Start with a verified migration digest, a dedicated source space and two
audience spaces on the same account. The caller supplies the approved
`Library`, `family` and `vacation` space IDs. This example puts application
metadata in the descriptor.

```rust
use fsync_client::references::Sharing;

let policy = library.declare(Sharing::CurrentAndFutureMembers, vec![]).await?;
let first = library.collection(family, b"Family").await?;
let second = library.collection(vacation, b"Vacation").await?;
let photo = library.create(b"Snow").await?;
let home = library.link(policy, &first, &photo, b"At home", vec![]).await?;
let trip = library.link(policy, &second, &photo, b"Ski trip", vec![]).await?;
library.update(&photo, b"First snow").await?;
library.annotate(&home, b"Family dinner", vec![]).await?;
library.unlink(&home).await?;
library.checkpoint().await?;
assert_eq!(library.links_in(&second, policy).list().await?, [trip]);
```

For files, use `create_file` with a `PutSource`, media type and descriptor.
`replace_file` publishes a new revision without rewriting each album.
The replaced file stays in storage and counts toward the owner's usage,
although no reader can open it. Ten replacements of a 1 GB video hold about
10 GB. `purge` releases every version of an object after the recovery
interval, but first requires `trash`, which ends all of its links. There is
no operation yet to release only the older versions.
The [range reader](../../crates/fsync-client/src/references/media.rs)
takes an exact `SharedObject` and a half-open range up to 32 MiB. Each
manifest and content request is authorized at the service. The reader
does not need credentials for the source storage pool. A stale revision
requires another current read.

### Query approved fields

Only include a field when the owner approves sending its values and changes
to the service. For example, this relation discloses display order as a
signed integer, even in encrypted spaces. Persist the generated field and
relation aliases in the app's mapping. Use a new declaration and a separately
approved backfill to expand disclosure.

```rust
use fsync_client::references::{Comparison, Field, Predicate, Sharing, Value, random_id};

let order = random_id()?;
let field = Field { id: order, low: 0, high: 1000, comparison: Comparison::Ordered };
let relation = library.declare(Sharing::IndexOnly, vec![field]).await?;
let rank = Value { field: order, value: 7 };
library.link(relation, &first, &photo, b"Private caption", vec![rank]).await?;
let filter = Predicate { field: order, low: 1, high: Some(10) };
let count = library.links_in(&first, relation).matching(filter).count().await?;
assert_eq!(count, 1);
```

`high: None` means equality. Supplying a high bound requests an inclusive
range and requires ordering consent. A missing field never matches. The
SDK checks the declaration before sending a predicate. The server checks
it again. A count transfers no link IDs. Lists follow object ID and
incarnation order. Sort or search encrypted captions locally.

For a reader use `subscription.links_in(&library, &album, relation)` with
a current-read declaration. The subscription must belong to the requesting
client, include this audience in its expected set and have signed coverage
at a complete cut. Without an approved field declaration in that album, a
reader cannot submit a filter. Both forms compare the server's final result
with the verified local selection. The first query builds an in-memory index
over the local links. Subsequent queries visit the selected relation in
that album. This works with both an SDK-managed subscription and an
application-owned cursor from `Subscription::new` after a complete,
verified delivery on the same device.

With the SQLite adapter, use `db.links_in(&library, &local_album_id)?`
to resolve an application primary key and the bound declaration together.
The result describes committed links. Local SQL also sees the user's drafts.

Each server request examines up to 2,048 candidates, including rows
pending cleanup. Use `.page_size(256)` for a smaller budget. Each page
runs in a read transaction and renews a five-minute continuation. A
title edit, a private caption edit or a link in another audience can
proceed during the scan. A policy change, an object lifetime change or a
link change in the selected audience requires a refresh and restart.
A change to the disclosed fields in this album and relation also restarts
filtered scans. Use local SQL for immediate or offline
results. Even a count verifies the answer against the local catalog.

### Deliver, resume and revoke

- The publisher signs the relation and admits each link against the current
  object, album, audience epoch and access policy. An existing link conveys
  read access only. Album writers may change link attributes. A collection
  manager can remove a link. Canonical changes, new grants and source
  lifecycle operations require the owner in this version.
- In an encrypted library, the publisher checks the signed history before
  sending keys. A reader waiting for keys sees `Preparing`. Keep a publisher
  available when membership changes. Call `provision` in bounded steps
  until `more` is false, then `checkpoint`.
- In a plaintext library, an authorized reader can read the photo as soon
  as the server accepts the link. There are no keys to send. `provision`
  has no work to do.
- In either mode, retry an interrupted operation with its original ID.
  If the server already accepted it, a retry can recover the same receipt.
  The receipt gives no new access. The server still checks permission for
  each read, new write and key delivery.
- Subscribe once per library with the expected audience space IDs. Use
  `Library::follow` repeatedly, including across restarts. Only use a
  catalog once the page sequence is complete. Check `progress().verified`
  for coverage of the requested audiences. A signed row by itself cannot
  prove that every other row arrived. An empty expected set or a partial
  album subscription cannot establish whole-library coverage.
- A new snapshot replaces the old projection as a unit. During an
  uninterrupted update the last complete view can remain available.
  Invalidation suspends the old view. A reader that completes a poll at
  least every 12 hours keeps its cursor while its memberships last. Keep
  polling through empty continuation pages. Each can renew access for
  another group of audiences. A single-album subscription renews only
  that album's audience. If the cursor expires, resume from a new snapshot.
  Never issue source deletes in response to an incomplete page, an omitted
  row or loss of membership.
- Remove one association with `unlink`. A second association or independent
  grant can still authorize a read. A membership change advances the
  policy head. A stale writer or query must refresh and reconsider access.
  A revision conflict needs application-level resolution. A removed reader
  cannot receive a new version by presenting an old cursor.
- `trash` retires one object lifetime. It invalidates all of its links at
  commit, even if the background worker has yet to prune the indexes. An
  owner restore during retention creates a new incarnation with no inherited
  links. Each new share requires approval.
- The SQLite binding commits the verified page, application rows and cursor
  together before sending a receipt. With page references enabled, the next
  regular poll can confirm that cursor after an interruption. Custom stores
  using `poll_guarded` can check `acknowledges_on_follow` after replay.
  Retry a pending receipt explicitly before compaction or on older servers.

### Operational limits

The background worker alternates between libraries. Each transaction
drains up to eight queued jobs from one library, with a combined limit of
128 records. A failure rolls back the whole page. For the rest of that
pass the worker handles jobs individually so it can skip a failed job
without blocking other work. The failed job remains queued for retry.

The protocol authenticates history and detects contradictions with locally
pinned state. A disconnected client cannot learn about a newer head that
the operator withholds. Coverage does not establish global freshness.

When you add a photo to an album, a reader who already has the album
can usually fetch just the new photo and link. The SDK asks for this
automatically when the server supports [link additions](../../PROTOCOL.md#adding-links-to-a-complete-view).
The SQLite adapter adds the rows together. If the reader already has the
photo through another album, the adapter reuses its local ID. Custom
projections should accept new object rows when `Applied::added_links`
is true. Keep checking `progress().verified` for a fresh checkpoint.

The reader can add up to 32 links to different photos at once. A reader
on version 3 can receive a link before its key. It keeps the other photos
visible and marks the new one as `Preparing` until the key arrives. A
version 2 reader needs the key with the link.

If you keep your own tables, use `Applied::changed_rows(policy)` only when
all the previous rows are present and every new row passes `Row::available()`.
If a row is missing, a key is pending or the method returns `None`, rebuild
from `catalog.rows(policy)` once the page is complete. Leave out each
unavailable photo or album and the links that need it. Rebuild again when
the key arrives. The photo can become readable without a change to its link.
This uses the local catalog and needs no extra request.

Use a **1 MiB page budget** if possible. In [one test](benchmarks/references.md#add-photos-to-an-album-that-a-reader-already-has),
one photo needed about 23 KB of responses and 32 needed about 342 KB.
The limit covers all the proofs too. Each scan can check up to 128
records. A checkpoint can use some of that space to check groups,
including groups outside the reader's view.

The server may have to send a fresh snapshot. This can briefly hide an
album even if the reader has a complete copy. Common reasons include

- The publisher had to certify the group before sharing a photo. This
  can happen on the first link to an encrypted album.
- The owner removed a link, changed access or added the same photo to two
  albums before the next poll.
- A new link arrived with another change, such as an edit to a private
  photo, a new album or a link the reader cannot see.
- A reader follows one album and another album in the same group changed.
  A change in an unrelated group can often be skipped when it happens
  on its own.
- A photo gets its missing key and another photo is added between polls.
- More than 32 links arrive between polls, or the approvals, access
  checks or links do not fit in one page.

Keep polling while the view is hidden. Show a loading message and leave
the source rows alone. If a reader is still loading a large album, another
access change can restart the work. Group imports into batches and give
readers time to catch up between bursts.

Older clients and servers use snapshots for visible additions when they
cannot agree on a page format. The current SDK can replay earlier pages
and keep working after a server rollback. Before rolling back an app,
save any unsent changes. SDKs that predate link additions cannot replay
kind 4. Version 2 cannot replay an addition that is still waiting for a key.

When an owner trashes a photo, the server checks up to 64 album links and
64 direct grants. It remembers the last affected position for up to 64
groups. Readers outside those groups can keep their place in a download or
a query. If a photo exceeds these limits or a cursor predates the retained
positions, the server asks for a fresh snapshot or query. Rows awaiting
cleanup can cause an extra restart.

Each deletion that affects several groups still writes a global change
record that older servers can read. One optional row per library records
which groups it covers. The server uses that row only when the positions
match the current change. If an older writer moves the global record, or
the row is absent, readers start over. This requires no client upgrade.

An object with many different paths can require a new distribution for each surviving path
after a membership change. Membership changes, full snapshots, the first
local query index and recovery should be measured on the target workload.

This is an opt-in implementation. The shipping adapter has one administrative
owner and three mapped tables. It does not implement cross-instance shares
or delegate canonical writes to other accounts. Avoid assuming a benchmark
of one popular object establishes capacity for an entire deployment.

- [Wire format and limits](../../PROTOCOL.md#optional-shared-object-references)
- [Measured requests, bytes, latency and cleanup](benchmarks/references.md)
- [End-to-end cases](../../crates/fsync-e2e/tests/e2e/references)
- [Disposable database and file matrix](../../scripts/test-references.py)
