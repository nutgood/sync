# A music library that works offline

[Open this library in Drive](#continue-in-drive)

Run the [Rust example](../../crates/fsync-e2e/examples/sqlite.rs) from the workspace root.

```sh
cargo run --quiet --locked --release -p fsync-e2e --example sqlite
```

The program starts a temporary loopback server, registers an account and enrolls
a second device. Each client has its own signing key and native file store. The
built-in development issuer handles enrollment locally. No account, token,
browser, SQLite CLI or running server is needed beforehand.

Both devices disconnect and edit the same track. The phone restarts while
offline and recovers its queued edit. Once reconnected, the clients reconcile
their changes. A newly enrolled tablet then opens the library after a checkpoint
and log pruning. Assertions check the data at each step. The program exits
with an error if a check fails.

## What happens to Low Water

The app gives each album a stable text ID. A track uses the composite primary
key `(album_id, track_no)`. Each device updates `('jetty-01', 1)`, so the app
can rename the song without changing its identity. The local `rotation` view
joins the album and track tables.

| Column and rule | Before | Desk offline | Phone offline | After sync |
| --- | --- | --- | --- | --- |
| Plays, `Merge::Counter` | 8 | 10 | 11 | 13 |
| Tags, `Merge::Set` | folk, new | folk, live | coast, folk, new | coast, folk, live |
| Notes, `Merge::Text` | Waves on tape. | Dawn. Waves on tape. | Waves on tape. Take 2. | Dawn. Waves on tape. Take 2. |
| Title, default register | Low Water | Low Water (live) | Low Water (edit) | Both alternatives remain |

The counter adds the two deltas, +2 and +3. The desk removed the original
`new` tag. The phone kept that original tag and added `coast`, so the
removal stands and both new tags survive. The text edits touch opposite ends
of the note. For the title, the app checks both revision authors and calls
`resolve` with **Low Water (harbor take)**. Both clients now report zero
conflicts.

## Adapt the example

1. Ship the same trusted `Schema`, version and column rules with every app
   instance. Open the same database name in the same space. A new library
   calls `initialize(SEED)` once to turn the app's local seed SQL into one
   shared baseline. A joining device calls `open` and reads that baseline.
2. Bind values with `execute` for one statement or use `transaction` for a
   group that must commit together. A successful write updates the local
   projection and queues a durable change. SQL executes locally. Sync
   transports encrypted logical changes.
3. Let the client sync loop run in an app. The demo disables it and uses
   explicit `flush` calls to control delivery order. Refresh the database
   handle after sync events. Inspect `status().pending` for unacknowledged
   writes and `rejected()` for events excluded from the projection.
4. Check `conflicts()` before treating a displayed value as final. A query
   shows one deterministic register value even while alternatives exist.
   Call `resolve` on the observed row and column to acknowledge those
   alternatives. The resolution itself is a new sync transaction.

The demo checks four transactions on the tablet, comprising the baseline,
two independent edits and the resolution. It also uses `at(original.through)`
to read the verified pre-edit chart. That cursor is a space log sequence.
Historical access depends on the retained application events and the
device's access to them.

## Keep a standalone copy

The default run exports in memory. Pass a **new filename** to keep the
**plaintext** schema and visible rows. The program refuses to overwrite an
existing file. Sync history, conflict alternatives and merge rules stay outside
the export. Keep protected data in a suitably private location.

```sh
cargo run --quiet --locked --release -p fsync-e2e --example sqlite -- --export library.sqlite
sqlite3 -readonly -header -column library.sqlite \
  'SELECT artist, track, plays FROM rotation ORDER BY plays DESC;'
```

A successful run puts Nora Vale's **Low Water (harbor take)** first with
13 plays, followed by **First Light** with 11. The example exports a normal
SQLite database with two tables and one view. Use a CLI that supports SQLite
`STRICT` tables.

## Continue in Drive

[Music.sqlite](../../drive/tests/data/Music.sqlite) is the 16 KiB export
from the completed Rust example. The Linux demo packages include the same
file. It contains synthetic data in two tables and a view. You can use either the downloaded sample or the export from the command above.

1. [Start Drive](../../README.md#start-the-demo), create a test account and
   pair a second browser profile. On the first device, choose **App data →
   Import SQLite**, then choose **Music.sqlite**. The ordinary **Upload**
   action stores the file as a single object. **Import SQLite** opens the
   schema and rows for editing and reconciliation.
2. Review the schema and choose **Check schema**. Under `tracks`, set
   `plays` to **Counter**, `tags` to **Set** and `notes` to **Text**. Keep the
   remaining values as registers. Choose **Import database** and wait for
   **Synced**. The import creates one baseline. The native app’s earlier
   transactions and merge policies are absent from the plaintext file.
3. On the second device, open **App data → Music**. Review the SQL and
   merge rules, then open the database. Select **SQL** in both browsers.
   Keep the browsers open and stop the demo server with Ctrl-C. On a
   shared host, disconnect just the two test devices instead.

Run the first update once in the first browser.

```sql
UPDATE tracks SET plays = plays + 2,
  tags = json_insert(tags, '$[#]', 'night'),
  notes = 'Intro. ' || notes
WHERE album_id = 'jetty-01' AND track_no = 1;
```

Run the second update once in the other browser.

```sql
UPDATE tracks SET plays = plays + 3,
  tags = json_insert(tags, '$[#]', 'tide'),
  notes = notes || ' Outro.'
WHERE album_id = 'jetty-01' AND track_no = 1;
```

Query the view on both devices while disconnected. The first reports 15
plays and the second reports 16.

```sql
SELECT artist, track, plays, tags, notes
FROM rotation ORDER BY plays DESC;
```

Start the server again in the same directory or reconnect the devices.
Wait for **3 transactions** and **Synced**. Run the query again on both.
The final count is **18** because the shared baseline of 13 counts once.
The tags include both `night` and `tide`, and the note reads
“Intro. Dawn. Waves on tape. Take 2. Outro.”

![The merged music library in the SQL console](drive/music-synced.png)

Choose **Export SQLite**. Store the download in a different directory from
the original. From the download directory, run the following in a terminal.

```sh
sqlite3 -readonly -header -column Music.sqlite \
  'PRAGMA integrity_check; PRAGMA foreign_key_check;
   SELECT artist, track, plays, tags, notes FROM rotation ORDER BY plays DESC;'
```

The integrity check returns `ok` and the foreign key check returns no rows.
The view shows the same four tracks. Editing this snapshot outside Drive
does not sync back. For app integration, see the [write path](sqlite.md#3-route-writes-through-the-handle).

The [browser test](../../drive/tests/music.spec.ts) repeats the import,
offline writes, merge and export. It checks for sample strings in outgoing
HTTP requests, imports the result again and verifies the new baseline.
On Node builds that include `node:sqlite`, it also checks the exported
tables, foreign key and view independently of WebAssembly.

## Measure a single edit

Run the [development benchmark](../../crates/fsync-e2e/examples/sqlite_bench.rs)
separately.

```sh
cargo run --quiet --locked --release -p fsync-e2e --example sqlite_bench
```

Each size gets a new space and a table with a text primary key, album,
title, duration, a play counter and an index on album and title. A recursive
SQL query seeds all tracks in one baseline. The edit increments the play
counter on `track-00042`. The benchmark then drops the handle, disconnects
and opens a new one against the same local store. It verifies the total
plays, row count and transaction count.

The table gives the median of [five native release runs](benchmarks/sqlite.csv)
for each column. The benchmark used Rust 1.100.1 and an AMD Ryzen 9
9950X on a shared Linux development machine. The video shows a separate
single run of the same benchmark.

These runs predate the [single-request route](small-writes.md) for small
changes. The client sent every seed and edit through the staged calls. It
now sends the edit in one commit call, so the timings and upload sizes below
do not describe the current client. The five runs have not been repeated.

| Tracks | Seed ms | Edit ms | Replay ms | Seed upload B | Edit upload B | SQLite export B |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 7.33 | 7.24 | 1.18 | 15,286 | 4,278 | 20,480 |
| 1,000 | 16.54 | 6.60 | 9.09 | 117,745 | 4,279 | 106,496 |
| 10,000 | 184.63 | 6.52 | 105.69 | 1,128,072 | 4,278 | 942,080 |

Seed and edit measure local work through the durable enqueue. Replay times
`Database::open` with previously synchronized ciphertext available locally.
The timers exclude server flushes, enrollment and export. Upload columns sum
request bodies for log append, chunk upload and manifest edges. The benchmark
now also counts the commit call. Headers,
transport framing, responses and control traffic are excluded. SQLite export
is the size of the final plaintext file.

The edit uploaded 4,278 or 4,279 bytes in every recorded trial. A single
check of the current client in a development build on December 29, 2026
counted 4,283 or 4,284 bytes in the commit call at the three sizes. At 10,000
tracks the recorded median local edit took 6.52 ms. The [incremental write path](../../crates/fsync-sqlite/src/incremental.rs)
copies the local SQLite image, records affected keys with temporary triggers
and re-reads those rows. It still needs memory for the copy. The 100-track
case falls below the 128-row threshold and uses full validation. User
triggers, unresolved conflicts or a large change can also require full
validation. Replay costs grow with the data and history. Measure both
operations on your target devices with your own schema.
