# Developer tools

Open a folder and choose **Account menu → Developer tools**. The name at the
top identifies the active space. Each tab exercises a Rust API from Draft 0.3
§13.4 through Drive's Wasm worker. Pair a second browser through **Devices**
for a two-client demo. Readers can inspect all three tabs. Writing requires
a writable space.

## Event log

Upload a file or save a mosaic. Open **Event log**, refresh and expand a row
to inspect its batch hash, account and device identifiers, device sequence
and operation kinds. Each page has 16 locally verified signed batches.
An earlier checkpoint can leave only a suffix of the log. The tab shows
the last compacted position and the latest verified position. The worker
keeps the encrypted envelopes and all key material out of the UI.

```rust
let log = space.log();
let mut after = 0;
loop {
    let page = log.read(after, 16).await?;
    if after < page.base {
        println!("History through {} has been compacted", page.base);
    }
    for row in &page.entries {
        println!("#{} ({} bytes)", row.seq, row.bytes.len());
    }
    after = page.next;
    if after >= page.through { break; }
}
```

The cursor is exclusive. The SDK accepts page sizes from 1 to 64.
`log.open(&row, index)` decrypts a single envelope locally. An authenticated
batch can contain an invalid operation. Applications must still validate its
payload. Use a named stream for application state that must survive log pruning.

## Mosaic

Open **Mosaic** on both devices. Choose **Try sunset** and **Save mosaic**.
On one device paint a pixel without saving. Change a different pixel on the
other device and save it. Both marks should appear on the first device.
Save there too and check the other browser. **Reset** discards unsaved changes.

[The reducer](../../crates/fsync-web/src/drive/developer.rs) starts with a
12 by 8 white canvas. Each save appends one encrypted event containing up to
96 changed pixels. Edits to different pixels coexist. On a single pixel the
last valid edit in verified log order wins. Device counts describe authors
of saved changes. Pending changes can move in the order on reconnect.

A simpler registered type could count increments.

```rust
use fsync_client::{Error, Space, streams::Entry};

async fn count(space: &Space) -> Result<u64, Error> {
    let counter = space.register_type("org.fsync.example.counter", 1,
        |n: &mut u64, entry: &Entry| {
            if let Ok(bytes) = entry.data.as_slice().try_into() {
                let value = u64::from_be_bytes(bytes);
                *n = if entry.through > 0 { value } else { n.saturating_add(value) };
            }
            Ok(())
        })?;
    counter.append(&1_u64.to_be_bytes()).await?;
    counter.state().await
}
```

Register the reducer locally on every client. It must be deterministic for
the same ordered input. A name and a nonzero version identify a stream within
one space. Changing the version opens a separate stream. Use
`space.stream(name, version)?.reader().await?` for an immutable view that
includes local queued events. The pair of device ID and entry ID identifies
an event across provisional and verified positions. The signed space log
contains only the verified portion.

`state()` replays the stream each time. A reducer that understands complete
replacement states can use `stream.compact(through, &state)` to replace a
verified prefix. Handle an entry with nonzero `through` as an initialization.
Take the state and `through` from the same reader, as `state()` opens another
one and includes queued events. Otherwise an event that arrives in between is
counted in the state and again after it.

```rust
let reader = counter.stream().reader().await?;
if reader.history_generation() > 0 {
    return Ok(()); // Members can read different parts of the stream.
}
let mut total = 0;
// `reduce` is the reducer registered for this stream.
reader.replay(|entry| {
    // Queued events are not part of the verified prefix.
    if entry.pending && entry.through == 0 { return Ok(()); }
    reduce(&mut total, entry)
}).await?;
reader.guarded().compact(reader.verified(), &total.to_be_bytes()).await?;
```

`guarded()` rejects the replacement if a grant without history arrives after
the reader was opened. The check at the start covers an earlier grant. After
one, the total of an earlier member includes events that later members must
not learn about, and the total of a later member leaves those events out for
everyone. An application that wants a new baseline anyway has to choose what
it contains, as described under
[sharing history](streams.md#sharing-history-and-recovery).

The mosaic does not compact its stream. Each event fits in up to 64 parts of
15 KiB, subject to the instance batch limit.

## Blobs

Choose **Blobs → Upload blob** and select a small binary file. Check that
its manifest ID matches on the second device, then download it there. The
object stays outside the visible folder tree. The SDK uses the same chunking,
encryption, integrity checks and streaming reads as regular files.

```rust
use fsync_client::{Error, PutSource, Space};

async fn sample(space: &Space) -> Result<(), Error> {
    let blobs = space.blobs();
    let object = blobs.put("sample", PutSource::Bytes(vec![2, 3, 5, 7]),
                           "application/octet-stream").await?;
    let range = blobs.get(&object, Some((1, 3))).await?.read_to_end().await?;
    assert_eq!(range, [3, 5]);
    space.flush().await?;
    let bytes = blobs.get_by_id(object.id(), None).await?.read_to_end().await?;
    assert_eq!(bytes, [2, 3, 5, 7]);
    Ok(())
}
```

A blob is immutable. `put` stages its upload and encrypted catalogue entry
together. A manifest ID identifies the stored ciphertext. Reading also
requires the descriptor and applicable space keys. Treat `BlobRef::to_bytes()`
as private data because it includes metadata and a wrapped key. The current
`get_by_id` implementation scans the catalogue, so retain a descriptor for
frequent lookups. The demo has no individual blob deletion operation.

## Checks

```sh
cargo test --locked -p fsync-e2e --test e2e -- streams::
./drive.sh test developer.spec.ts
```

The native tests cover offline restart, stream compaction and recovering
application events and blobs after log expiry. Chromium checks two-device
drawing and blob transfer, pagination, mobile layout and reader permissions.
