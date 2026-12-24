# Local file storage under load

The largest throughput gains were on servers handling concurrent uploads.
A single browser moving a large file saw much smaller changes.

## Signed requests

The [request samples](signed-uploads.csv) cover 24,996 uploads in 108
measurement windows. These are complete file operations. Each includes a
reservation, a PUT of opaque random chunks, a 512-byte manifest, edge
registration and a signed commit. The server test excludes client-side
chunking, encryption and decryption.

| 32 clients | File payload | Uploads/s before | Uploads/s after | p95 before | p95 after |
| --- | ---: | ---: | ---: | ---: | ---: |
| SQLite | 256 KiB | 22.0 | 157.6 | 1,804 ms | 263 ms |
| SQLite | 2.75 MiB | 21.1 | 111.2 | 2,244 ms | 362 ms |
| PostgreSQL 19 | 256 KiB | 83.1 | 83.7 | 498 ms | 476 ms |
| PostgreSQL 19 | 2.75 MiB | 23.5 | 75.6 | 1,804 ms | 519 ms |

Each value is the median of three runs. The p95 column takes the median
of the three per-run percentiles. For a single client uploading 2.75 MiB,
SQLite went from 9.6 to 12.0 files/s and PostgreSQL from 8.5 to 9.5.
PostgreSQL throughput for the smaller payload at 32 clients barely changed.

The experiment used three local release builds. Each occupied each position
in the run order once per combination of backend and payload size.

- `control` at [283e630](https://github.com/nutgood/sync/commit/283e630e9c7819c219f653c3ba089d5617c12161) was the comparison baseline.
- `pipeline` at [715bd5c](https://github.com/nutgood/sync/commit/715bd5c91403b30fa24255294d5ae660d07f0ce6) includes replicated cleanup decisions, a file install journal, grouped SQLite commits and reduced lock contention. It writes the temporary file while the cleanup record commits.
- `overlap` at [c50a086](https://github.com/nutgood/sync/commit/c50a086ff710310f54fb282c212470a09b17932d) also flushes newly created parent directories concurrently with the temporary file. All required flushes and the journal commit still precede installation.

The table compares the first and last builds. The last step alone had
mixed results on PostgreSQL for 2.75 MiB at 32 clients. In paired runs its
throughput changed by about −12%, +17% and +1% compared with `pipeline`.
These short runs cannot resolve small differences reliably.

To repeat one combination, follow [the API benchmark](../../../scale.md#measure-api-operations).
Use one API with local file storage and a fresh database. Start with an empty
report path each time.

```sh
FSYNC_BENCH_OUTPUT="$PWD/one-run.jsonl" FSYNC_BENCH_STORE=sqlite \
  FSYNC_BENCH_WORK=upload FSYNC_BENCH_BYTES=262144 FSYNC_BENCH_CHUNKS=11 \
  FSYNC_BENCH_CLIENTS=1,8,32 FSYNC_BENCH_SECONDS=5 FSYNC_BENCH_TRIALS=1 \
  cargo test --locked --release -p fsync-server --test scale \
  -- --ignored --exact signed_api_load --nocapture
```

Repeat with `FSYNC_BENCH_CHUNKS=1`. For PostgreSQL use `FSYNC_BENCH_STORE=postgres`
and `FSYNC_TEST_DATABASE_URL_FILE`. Each client waits for its own commit before
starting the next upload. Elapsed time includes finishing in-flight operations.

## Browser transfers

The [browser samples](browser-transfers.csv) compare the same `control` and
`overlap` API builds with separate Drive and Sync origins. Both used the
Drive web assets from [715bd5c](https://github.com/nutgood/sync/commit/715bd5c91403b30fa24255294d5ae660d07f0ce6).
The measurements include real browser encryption, synchronization and
saving the file from a second device profile.

| Database | API link | Upload before | Upload after | Download before | Download after |
| --- | --- | ---: | ---: | ---: | ---: |
| SQLite | Loopback | 7.569 | 7.276 | 3.119 | 3.138 |
| SQLite | 1 Gbps, 10 ms | 10.423 | 10.060 | 8.446 | 8.425 |
| SQLite | 200 Mbps, 150 ms | 49.435 | 48.860 | 44.004 | 44.060 |
| PostgreSQL 19 | Loopback | 7.697 | 7.457 | 3.128 | 3.124 |
| PostgreSQL 19 | 1 Gbps, 10 ms | 10.494 | 10.103 | 8.476 | 8.511 |
| PostgreSQL 19 | 200 Mbps, 150 ms | 49.473 | 49.938 | 43.366 | 43.731 |

Each cell is a median in seconds for 1,000,000,000 input bytes. The
[transfer harness](../../../../drive/tests/transfer-bench.spec.ts) paired two
new Chromium 158 profiles on disk for each build, database, link and round.
It transferred 1, 10, 100 and 1,000 decimal MB in sequence and checked
the receiver's saved bytes against the original in 4 MB blocks.
There were 144 upload and cold download pairs. Build order alternated
by link, database and round.

- `feedback_ms` measures the first DOM update after selecting a file.
  `local_ms` measures when the sender can open it locally.
- `upload_ms` ends when the second profile sees the file.
  `download_ms` measures the first save from that profile. Times exclude
  subsequent verification of the saved output.
- `sent` and `received` are byte counts on the API link, including
  protocol overhead. `upload_MBps` and `download_MBps` divide the
  original input size by the respective elapsed time.

Follow [the browser benchmark](../../../scale.md#measure-drive-in-a-browser)
with `DRIVE_BENCH_REPEAT=1`, setting `DRIVE_BENCH_FIRST` to the round
number and reusing the same input files across builds. Run `local`,
`fiber` and `remote` separately. The relay imposes bandwidth and round-trip
delay on API traffic. It does not model packet loss or regional failures.

Both experiments used one Linux x86-64 host with a Ryzen 9 9950X,
local NVMe storage, and either SQLite or a standalone PostgreSQL 19
instance. These figures cannot predict a particular NFS export, shared
bucket, synchronously replicated database or petabyte-scale installation.
