# Small writes

A browser with an open space can now save a small file in one API
request. The server uses two database transactions. A change with no
file, such as an update to a SQLite counter, uses one transaction.

To watch one save, [follow a small upload](playground.md#follow-a-small-upload)
in the browser. Click each transaction to see the rows it changed.

Open [the offline report](benchmarks/README.md) and choose API, then
Small writes or Write load. To start on the browser measurements, run
`npm run report:writes` in `drive` after `npm ci`. Open
`dist/sync-writes.html` at the repository root. The report works offline.

## What changed

Suppose you save a 21-byte text file in an encrypted space. The SDK
encrypts the file on your device. The file fits inside its manifest,
the record that tells another device how to read it. The SDK signs
the change and includes the last log position it has verified.

1. The SDK sends the signed change, manifest and any small file parts
   in [one request](../../PROTOCOL.md#post-v1spacesspace_idcommit).
2. In the first transaction the server checks the session, permission
   to write, signature and log position. It checks which parts the
   space already has. It reserves quota for the missing bytes and
   records enough information to clean them up after a crash.
3. The server writes the missing bytes to storage. It holds no database
   transaction or space lock while it waits for storage.
4. In the second transaction the server checks access, placement and
   the signed log position again. It registers the file parts, charges
   for storage, releases the reservation and publishes one log entry.
   Readers can now see the change.
5. The reply includes the signed record, its position, the new log
   head and the caller's storage totals. The SDK checks the record
   against its own signed bytes and runs the same verifier it uses
   when reading the log. Drive can update the storage meter from
   that reply. It also stops asking for the storage layout every
   time it redraws a managed folder.

A small update with no new file skips the reservation and storage
steps. On PostgreSQL, a server in a cluster can count the request
against the shared rate limit in the first transaction. A rejected
request can need a separate debit if the transaction rolls back.

## What the browser measured

We ran release builds of `2be1ec8` and `c7234e0` on the same machine. Each figure
is the median of five saves. These counts include work for the whole selection.

| Action on a local link | API calls | CORS preflights | PostgreSQL transactions | SQL statements |
| --- | ---: | ---: | ---: | ---: |
| Drive, one file | 13 → 1 | 13 → 0 | 32 → 2 | 177 → 32 |
| Drive, eight files in one selection | 13 → 1 | 13 → 0 | 32 → 2 | 252 → 32 |
| SQLite, add one to a counter | 4 → 1 | 4 → 0 | 8 → 1 | 50 → 17 |
| Browser SDK, one `put` | 9 → 1 | 9 → 0 | 24 → 2 | 155 → 32 |
| Browser SDK, eight independent `put` calls | 65 → 1 | 65 → 0 | 178 → 2 | 1,219 → 32 |

| Time to save | Local | 40 ms round trip | 150 ms round trip |
| --- | ---: | ---: | ---: |
| Drive, one file | 731 → 98 ms | 783 → 116 ms | 2,561 → 232 ms |
| Drive, eight files | 726 → 129 ms | 804 → 148 ms | 2,598 → 264 ms |
| SQLite, add one | 96 → 26 ms | 414 → 101 ms | 1,296 → 206 ms |
| SDK, one file | 136 → 72 ms | 851 → 108 ms | 2,843 → 213 ms |
| SDK, eight independent saves | 1,144 → 89 ms | 6,162 → 137 ms | 20,582 → 242 ms |

[All 150 browser samples](benchmarks/small-writes.csv) come from
[the browser test](../../drive/tests/write-budget.spec.ts). It uses
the Rust client in WebAssembly, Chromium 158, separate Drive and Sync
origins, PostgreSQL 19.0 and local file storage. Each file contains
21 bytes. The writer signs in and completes a warm-up write before
timing starts. Live sync stays on. The browser can reuse a CORS
preflight, the extra request that checks whether an origin may send
a request with these headers. A first request or an expired permission
can still need one.

Drive timing starts at the file picker. It includes the wait for a
new row, the Synced status and the storage meter. The SDK test waits
for `space.flush()` after the file saves. For SQLite it waits for the
pending queue to empty. After the timed SDK runs, a second device
reopens its replica, checks the final counter and reads every file.

The local tests add no delay. The home link allows 50 Mbps up and
250 Mbps down. The distant link allows 200 Mbps each way. The relay
shares bandwidth across connections including WebSockets. It models
delay and bandwidth. A real network may also lose packets or change
speed during a transfer.

The test counts HTTP requests and SQL work for another 750 ms after
the timer stops. This catches delayed reads and can also count an
unrelated maintenance pass. PostgreSQL logs statements by connection.
We count each transaction start and each standalone statement outside
a transaction. We count retries. The statement total excludes transaction
boundaries. The writer count includes transactions opened for writing,
even if they made no change.

## How the SDK chooses a route

The server advertises `limits.commit_bytes`. The current limit is
256 KiB including the signed change, framing, manifests and file
parts. A request can contain at most 24 manifests and 48 objects in
total. A file of 256 KiB usually needs the staged route because its
manifest and signature also take space.

The SDK can group nearby file saves to different nodes in the same
space. Each save keeps its own local receipt. The browser can group
a burst of `space.put` calls without starting a delay for a single
save. Two writes to the same file remain in order. To make a selection
atomic, use [`putMany` or `Space::put_many`](transfers.md#save-and-read).

If another device moves the log forward first, the server declines
the stale write. The client reads and verifies the new log, checks
the pending changes again and retries. A rejected group can split so
one file can succeed even if a later file would exceed the quota.

If the connection drops, the SDK keeps the exact signed batch and the
list of local receipts across restart. It can replay that batch without
charging twice for the same file. If the reply lacks a usable record,
the SDK reads the log. If a checkpoint has replaced the relevant log
and the SDK cannot prove the outcome, it keeps the affected files for
export. See the [recovery tests](../../crates/fsync-e2e/tests/e2e/compact.rs).

Large or partly uploaded files, index pages with dependencies and
servers without this extension still use the staged calls. We also
ran the browser test with the earlier client against the new server
and with the new client against the earlier server. Both used the
staged calls. A second device could read each SDK file and the final
counter in both cases.

A new client may need to refresh a cached discovery document after a
server upgrade. Finish outstanding commits before downgrading a client that
shares the same local store. Older clients cannot decode a pending
group.

The one-request budget covers a warm writer with no conflict. A cold
start, session renewal, storage move, conflict, retry or a full
`sync.flush()` across all spaces can add requests. Other devices
fetch changes separately. The measurements here cover PostgreSQL.
They do not establish transaction counts for FoundationDB.

## Check the budget

Use a regular account with the [Drive build tools](../../README.md#start-the-demo)
and PostgreSQL 19. Put `postgres`, `initdb` and `pg_ctl` on your
`PATH`. The test creates a private database with a local Unix socket
and removes it when done. It never takes the address of a running
database. For a single check run `./drive.sh test-writes`. To save
five observations of each action for each link, run the following
commands from the repository root.

```sh
out=$(mktemp -d)
for profile in local home remote; do
  DRIVE_WRITE_PROFILE="$profile" DRIVE_WRITE_REPORT="$out/$profile.jsonl" \
    ./drive.sh test-writes || exit 1
done
```

[CI](../../.github/workflows/write-budget.yml) uses the local profile.
Every sample must make exactly one `POST /commit` in its space and
zero preflights. A file save can issue at most 38 SQL statements.
The counter can issue at most 22. The median transaction count must
stay at or below two for files and one for the counter. A single
sample can include up to three additional transactions for periodic
work. CI records elapsed time for inspection. A busy runner can be
slow even if the number of calls stays the same.

To measure an older build, use the same Playwright test and its
helpers with that build's Drive, SDK example and server binaries.
Run it from `drive` with `DRIVE_WRITE_BUDGET=record`,
`DRIVE_BIN`, `DRIVE_WEB_BIN`, `DRIVE_BENCH_WEB_BIN` and an absolute
`DRIVE_WRITE_REPORT` path. Set both web variables to the same
`drive-web` binary. Use `npm test -- --workers=1 tests/write-budget.spec.ts`.
This mode keeps the read-back checks and records counts without
enforcing the new budgets. The launcher always enforces the budgets.

To compare two runs, pass the three new JSONL paths first, then
`--before` and the three earlier paths. The exporter checks every
link, action and trial and excludes request paths.

```sh
python3 drive/demo/performance/record.py small-writes \
  after/{local,home,remote}.jsonl --before before/{local,home,remote}.jsonl \
  > small-writes.csv
```

## How many writes can the server handle?

We also tested the HTTP API directly. We used one release build for
both routes, so the staged calls benefit from the database improvements
too. A native client signed each change. For each file it signed three
operations and sent a 512-byte manifest with random contents and no
separate parts. This tests the write path without the cost of running
a browser or encrypting files.

The test used 96 independent accounts. Each account waited for one
write to finish before starting the next. A single API server with
eight worker threads, the clients and PostgreSQL 19.0 ran on the same
Linux host with a Ryzen 9 9950X and local SSD storage. The API used
loopback HTTP. PostgreSQL used a Unix socket. The test raised rate
and burst limits to 50,000 and left periodic Sync workers off.
PostgreSQL still ran its own checkpoints and vacuum jobs.

Each cell below gives the median of three runs. Each run lasted
12 seconds plus time to finish outstanding writes. Each pair of
routes shared a fresh database for all three runs. The staged
file or plain log call went first in each pair.

| Write | Pool size | Writes per second | 95th percentile | Pool checkouts per write |
| --- | ---: | ---: | ---: | ---: |
| File | 12 (default) | 119 → 274 | 938 → 476 ms | 11.01 → 2.01 |
| File | 64 | 236 → 1,070 | 447 → 137 ms | 11.01 → 2.10 |
| Log entry | 12 (default) | 844 → 842 | 153 → 140 ms | 2.00 → 1.00 |
| Log entry | 64 | 4,018 → 3,625 | 40 → 41 ms | 2.03 → 1.03 |

A checkout means the server borrowed a database connection. Retries
add checkouts. The CSV also gives the number of committed write
transactions and the number of retries. For the full count of read
and write transactions, see the browser test above.

For a log entry alone, both routes use one HTTP request. The commit
reply includes the signed record and the account totals. That saves
work for the browser even when the server handles about the same
number of writes. With 64 connections, we ran three more pairs
with the commit route first. Both routes handled 3,844 writes per
second. The gap in the first comparison did not repeat. The database
ran several checkpoints while we measured the second set.


The short file runs with 64 connections ranged from 823 to 1,198
writes per second on the new route. To see whether the server could
keep up that pace, we ran each route for three consecutive minutes.
Each route started with its own empty database. We kept the same
accounts, log history and files between minutes.

| Minute | Staged files per second | Commit files per second | Staged 95th percentile | Commit 95th percentile |
| --- | ---: | ---: | ---: | ---: |
| 1 | 162 | 1,128 | 692 ms | 126 ms |
| 2 | 161 | 823 | 678 ms | 152 ms |
| 3 | 161 | 842 | 667 ms | 149 ms |

The new route saved 167,938 files across the three runs. The staged
route saved 29,295. Neither run had a database timeout or a failed
write. Some transactions had to retry. At the median, the new route
retried 4.46 times per 100 files. The staged route retried 0.84 times.
We saw a large gain, but this machine did not sustain 1,000 file
writes per second in every minute. Other workloads, remote storage,
pool sizes and durability settings can give different results.

### Repeat the load test

See [Measure API operations](../scale.md#measure-api-operations) for
the database and storage settings. Set `FSYNC_TEST_DATABASE_URL_FILE`
to a connection file for a **disposable** PostgreSQL 19 database.
Use a new database for each command in the table below. Each output
file must be new.

```sh
export FSYNC_BENCH_STORE=postgres FSYNC_BENCH_REPLICAS=1
export FSYNC_BENCH_CLIENTS=96 FSYNC_BENCH_TRIALS=3
measure_sync_writes() {
  FSYNC_BENCH_POOL="$1" FSYNC_BENCH_SECONDS="$2" FSYNC_BENCH_WORK="$3" \
  FSYNC_BENCH_OUTPUT="$PWD/$4.jsonl" \
    cargo test --locked --release -p fsync-server --test scale -- \
    --ignored --exact signed_api_load --nocapture
}
```

| Run | Command |
| --- | --- |
| Files, default pool | `measure_sync_writes 12 12 inline,commit-inline files12` |
| Files, larger pool | `measure_sync_writes 64 12 inline,commit-inline files64` |
| Log, default pool | `measure_sync_writes 12 12 append,commit-append log12` |
| Log, larger pool | `measure_sync_writes 64 12 append,commit-append log64` |
| Reverse log order | `measure_sync_writes 64 12 commit-append,append reverse` |
| Staged files over time | `measure_sync_writes 64 60 inline staged` |
| Commit files over time | `measure_sync_writes 64 60 commit-inline commit` |

This command rebuilds [the server samples](benchmarks/write-load.csv)
from the seven output files.

```sh
python3 drive/demo/performance/record.py write-load \
  files12.jsonl files64.jsonl log12.jsonl log64.jsonl \
  --repeat staged.jsonl commit.jsonl reverse.jsonl > write-load.csv
```

For a printable report, run `npm run report:writes:pdf` in `drive`.
The PDF has a page for each browser and server test setting.
