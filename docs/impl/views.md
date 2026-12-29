# File views and published indexes

The view API in Draft 0.3 §§9 and 13.1 lets an application index metadata
within a space. Drive ships two projections. Other applications can define
different keys and filters in Rust.

## Try it in Drive

1. In an empty **My drive**, choose **Add sample files**. Open **File
   views** from the sidebar. A view covers the current space, including
   nested folders, and stops at mounts. To view a separate shared space,
   open that space before choosing **File views**.
2. Choose **File type → Documents**. The sample set has six matching files
   out of eight, including *Packing list.txt* inside *Travel plans*. The
   groups use declared media types. The Documents group covers regular files
   such as text and PDF files. Collaborative document nodes are excluded.
   **Size** groups files by byte count, largest first. The thresholds are
   100 KiB, 1 MiB and 10 MiB. **Load more files** requests another 32 rows.
3. Switch back to **File type**. As an editor, choose **Publish index** while
   online. Drive flushes pending writes, publishes all groups for that preset,
   then flushes the publication. Publishing leaves access to the space
   unchanged. The Size preset has its own index.
4. On a paired browser, open the same space and choose **File views →
   Images**. **Published index** means Drive sampled the range. **Verify
   index** compares the whole index against a local rebuild. Expect
   **Verified index** and two of eight files. Viewing the rows requires
   metadata and index pages, without fetching the file bodies.
5. Upload another text file on the first device. After sync, the other
   browser should show **Local view** and two images out of nine files.
   Choose **Update index**, then select a row to open the current file.
   Drive checks its name, kind and version before opening it.

## Rust API

```rust
use fsync_client::{Error, Space, views::{ViewDef, ViewField as F, ViewQuery, ViewRead}};

async fn albums(music: &Space) -> Result<(), Error> {
    let index = music.define_view(ViewDef::filtered(
        "byArtist",
        1,
        vec![F::Meta("artist".into()), F::Meta("album".into()), F::Name],
        vec![(F::Kind, "file".into())],
    ))?;
    let mut query = ViewQuery::prefix(vec!["Boards of Canada".into()]);
    query.start = Some(vec!["Boards of Canada".into(), "G".into()]);
    query.end = Some(vec!["Boards of Canada".into(), "H".into()]);
    query.limit = 32;

    let mut updates = index.subscribe(query.clone())?;
    let first = updates.next().await?;
    // Subsequent next() calls wait for changes. Drop the handle to unsubscribe.
    if let Some(after) = first.next {
        let next = index.query(ViewQuery { after: Some(after), ..query.clone() }).await?;
        println!("{} more tracks", next.rows.len());
    }

    // Publication requires write access and a verified sync position.
    music.flush().await?;
    let published = index.publish().await?;
    music.flush().await?;
    let checked = music.view("byArtist")?.query(ViewQuery {
        read: ViewRead::Verify, ..query
    }).await?;
    println!("{} encrypted pages, result from {:?}", published.pages, checked.source);
    Ok(())
}
```

Register definitions on each device after opening the space. Use `ViewDef::new`
for a tuple of fields, `ViewDef::filtered` to add equality predicates or
`ViewDef::custom` with a pure Rust function returning `Option<Vec<ViewValue>>`.
Returning `None` excludes the node. Supply the complete source bytes for custom
functions, including helpers. Drive's two presets use `include_bytes!` in
[the Wasm adapter](../../crates/fsync-web/src/drive/views.rs). Built-in
column programs use a versioned canonical CBOR expression as their source.
Both forms use the protocol's domain-separated code hash. Applications must
bump the version whenever projection or filter semantics change. No projection
code is installed from a remote device.

Use a nonblank view name up to 255 UTF-8 bytes without NUL. Defining the
same name, version, code hash and tuple width again reuses the registered
index. A changed definition under the same name needs a higher version.

A key contains 1–16 fields. Missing values sort before booleans, signed integers,
UTF-8 strings, then byte strings. The encoding uses ordered type tags, big-endian
integers with a flipped sign bit, escaped zero bytes in variable-length fields
and the 16-byte node ID as the final tie-breaker. The resulting key must fit in
2,048 bytes and the result row in 65,536 bytes. Oversize inputs return an error.
Prefix components are exact. The lower bound is inclusive and the upper bound
exclusive. Prefix and range constraints intersect. Each page defaults to 128
rows and allows 1–1,024. `page.total` counts all rows and `page.matching`
counts the full range before paging. Continue by passing `page.next` as
`query.after`. A cursor orders results without freezing the replica across
calls. Restart paging on changes when a consistent result is required.

## Local reads and invalidation

The local builder scans the folded provisional tree, including queued changes.
It skips the root, removed nodes, nodes moved out of the space and descendants
of deleted folders. Mounts are ordinary nodes. The Drive projections select
only regular files. An index is sorted and cached in memory for the lifetime
of that tree snapshot. New writes, cancellation, verified remote edits and
checkpoint adoption invalidate this cache and wake subscribers. Invalidations
can coalesce. A change stays due until `ViewSubscription::next` returns a page,
so a call can time out or fail and the next one still delivers it. Local builds take O(n) memory and O(n log n) time. A cold device
may need to fetch missing tree pages. Full verification and publication have
the same scan cost, so the default read tries a published range when possible.
A file or folder [offline selection](offline.md) protects neither a complete
local view of the space nor the separate published index.

## Publication and verification

A publication uses the standard Prolly parameters and space tree keys. It
derives the chunk key and nonce for each page using the epoch's
`K_view(name, version)` as the chunk algorithm's deduplication key. The root
page is a manifest. Branch manifests register child edges, bottom up. Identical
pages in the same epoch and view version can reuse ciphertext. The
`Publication.pages` and `bytes` fields include reused pages before server
deduplication. `ViewPage.pages` counts fetched index pages for the range and
count query, excluding descriptor lookups and checks against the tree.
The index references file versions but does not retain file data independently
of the space. Use `Space::node_by_id` and the ordinary file API to open a row.

A single signed outbox batch contains the protocol `View` op followed by an
encrypted root metadata write under `fsync.view.<name_tag>`. Its versioned CBOR
descriptor records the source log position, epoch, code hash, manifest and
edges, chunk MAC, Prolly root hash, level and count. This lets a new device
discover the publication from a checkpoint after log truncation. Names,
projection fields, group keys and results stay encrypted. The host sees
opaque tags, object identifiers, ciphertext sizes and access patterns.
The [server](../../crates/fsync-server/src/domain/commit.rs) records a
direct manifest reference for a view. Superseded view roots remain until
space purge under [server decision SI-12](decisions/server.md).

### Freshness after a checkpoint

For a descriptor covering verified sequence `s`, the expected announcement is
the batch at `s + 1`. If the batch is still present, the reader checks the
view operation and its paired root metadata write against the descriptor.
If the batch was pruned, the verified base checkpoint must be at **exactly**
`s + 1` and its root must already contain the same descriptor. A matching
field in the current overlay alone is insufficient.

At most 64 later batches may intervene. Each must still be readable and
contain only another view's announcement and paired root metadata write.
A later announcement of the same view, unrelated edit, missing later batch
or outstanding provisional edit forces a local result. This catches an index
staged before a concurrent edit and delivered after that edit’s checkpoint.

### Reading and interpreting results

- `ViewRead::Local` builds from the folded tree. `ViewSource::Local` also
  applies when there is no publication for the registered name and version.
- `ViewRead::PreferPublished` is the default. It checks compatibility and
  freshness, then fetches and verifies encrypted pages for the range and
  count. It checks rows at offsets 0, 32, 64 and so on, plus the last row
  on each page, against the tree, including ancestor visibility. `ViewSource::Published`
  still trusts the writer for unsampled rows and omissions.
- `ViewRead::Verify` also checks the rebuilt root hash, level and count.
  Require `page.source == ViewSource::Verified` if a matching publication
  matters to the application. A successful query can return local rows
  instead.
- `Outdated`, `Incompatible` and `Rebuilt` identify local results after a
  freshness failure, code mismatch or unusable index respectively. A failed
  sample or root comparison rejects the same publication on subsequent
  queries of the handle. Transient fetch failures can be retried. Space
  faults, tampering, store errors and host errors propagate.

## Verification

```sh
cargo test --locked -p fsync-client --lib -- views::
cargo test --locked -p fsync-e2e --test e2e -- views::
./drive.sh test views.spec.ts
```

The [native tests](../../crates/fsync-e2e/tests/e2e/views.rs) cover
publication races across pruning, damaged pages, role checks and restart.
The paired-browser and pagination scenarios are in
[views.spec.ts](../../drive/tests/views.spec.ts).
