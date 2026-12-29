# Performance samples

See [Small writes](../small-writes.md) for browser calls, PostgreSQL
work and the time to save one file, eight files or a SQLite change.
In the offline report, open API and choose Small writes or Write load.
To open on Small writes, run `npm run report:writes` in `drive`. Run
`npm run report:writes:pdf` to include a printable copy. Both editions
use [150 browser samples](small-writes.csv) and
[36 server runs](write-load.csv).

See [Space transfers](space-transfers.md) for the managed and native
storage comparison, raw folder timings and reproduction steps.
[Shared albums](references.md) covers an interrupted reconnect, the
cost of overlapping access and a 2.1 million link index.

The [offline report](../../../drive/demo/performance/Performance.svelte)
reads the recorded CSV files in this directory. It works directly from disk, with
no Sync account or network connection. From the project root, run these
commands with Node 24 and npm.

```sh
cd drive
npm ci
npm run report
```

Open `dist/sync-performance.html` at the repository root. Drive opens on
**Release upgrade**, which compares two pairs of published images with
PostgreSQL and NFS. Choose **Earlier clients** to compare the original
browser optimization with a fixed API. Select **Profiles** to compare
links at one file size. Select **File sizes** to see elapsed
times and effective rates on a single link. Choose a row label to inspect
it in the charts. Expand the timing details for the individual runs.
**CSV** saves the data for the current view. The capacity page also
links to the chunk samples and FoundationDB space measurements.
The location bar keeps the selected Drive comparison, SDK study or
hosting study. For example, append `#hosting/reconnects` to open the
reconnect trials directly or `#drive/earlier` to see the client study.

Install Chromium with `./node_modules/.bin/playwright install chromium`
or set `DRIVE_BROWSER_PATH` to an existing Chromium executable. From
`drive`, run `npm run report:check` to exercise the offline report and
compare the exported CSV data with the sources. It also checks the SDK
totals below. Run `npm run report:pdf` for the complete report at
`dist/sync-performance.pdf`. For just the 11 Drive pages, pass `--drive`
to the exporter after building the HTML.
For the 25 space transfer combinations, use `npm run report:spaces` and
`node demo/performance/export.mjs ../dist/sync-spaces.html --spaces`.

```sh
node demo/performance/export.mjs ../dist/sync-performance.html --drive
```

Both exports use the same output path.

For the album report, run the following commands from `drive`.

```sh
npm run report:albums
node demo/performance/export.mjs ../dist/sync-albums.html --albums
```

Open `dist/sync-albums.html` and choose **Sharing** for a replay of
[one photo in two albums](../references.md). Follow the reader and
publisher timings, then choose **SQLite** for the later receipt and
cleanup changes. **Large index** opens the separate storage experiment.

For an edition that opens on the standalone SDK, run the following
commands from `drive`. The PDF contains the fourteen SDK pages.

```sh
npm run report:sdk
node demo/performance/export.mjs ../dist/sync-sdk-transfers.html --sdk
```

For a report that opens on the self-hosting studies, run the following
commands from `drive`. The HTML includes every view. The 52-page PDF includes
the hosting studies and capacity chart.

```sh
npm run report:hosting
node demo/performance/export.mjs ../dist/sync-hosting.html --hosting
```

### Check changes to the benchmarks

Run these after changing a harness, a report or a recorded table. They
need no account or server and record no new measurements. The last two need
`npm ci` and Chromium.

```sh
python3 scripts/test-benchmark-commands.py
python3 scripts/test-space-transfer-results.py
python3 scripts/test-transfer-results.py
python3 scripts/test-reference-results.py
python3 scripts/test-plan-capacity.py
cargo test --locked -p fsync-bench
# Cargo builds examples in a workspace test but does not run their tests.
cargo test --locked -p fsync-e2e --example sqlite_bench
cd drive
npx playwright test tests/benchmark/compare.spec.ts tests/benchmark/host.spec.ts
npm run report:check
```

## What was measured

These are local experiments from December 2026. Each comparison uses
its own builds and workload. Results describe those runs. Each card has
its own scale. Small differences can reflect variation between runs.

| Data | Samples | Interpretation |
| --- | ---: | --- |
| [Release upgrade](split-transfers.csv) | 120 | Four sizes, five links, two pairs of signed images and three trials on PostgreSQL and NFS. See [setup and timing](#release-upgrade). |
| [Release upgrade selections](split-selections.csv) | 30 | The same setup with one selection of 24 files per trial. Each file contains 64,000 bytes. |
| [Drive transfers](streaming.csv) | 168 | Four sizes on five combined-host links and two links with separate Drive and Sync origins. Compare `3a3f641` and `9f555ee` with the same API within a given deployment. See [timing and reproduction](../drive-transfers.md). |
| [Drive selections](selections.csv) | 42 | The same clients and links with 24 files of 64 kB each. Upload ends when the peer lists all names. Download ends when it saves the ZIP. |
| [Space transfers](space-transfers.csv) | 300 | Four layout and privacy combinations, five network profiles, five workloads and three trials per case. See [space transfers](space-transfers.md). |
| [Earlier space transfers](space-baseline.csv) | 100 | Single run per case on the earlier build. |
| [Sync clients](clients.csv) | 1,654 | Two standalone browser deployments compared with Drive, native transfers, SQLite attachments and two intermediate optimization studies. See [methods](#sync-clients). |
| [Browser save destinations](destinations.csv) | 96 | Private file handles and IndexedDB blocks in Firefox and Chromium. See [the save study](#browser-save-destinations). |
| [Browser exports](exports.csv) | 288 | Paired user-facing file and ZIP downloads in Chromium, Firefox and WebKit. See [the export study](#browser-exports). |
| [API builds](servers.csv) | 160 | Hold the client fixed and alternate between two API binaries on the same PostgreSQL and S3 setup. See [the server comparison](#api-builds). |
| [File transfers](transfers.csv) | 144 | Two paired Chromium profiles, four sizes, six link and storage setups, two builds and three trials. See [timing and reproduction](../drive-transfers.md). |
| [Object transfers](object-transfers.csv) | 72 | Same browser measurements on three links with PostgreSQL 19, a synchronous standby and RustFS on NVMe. Compare `3a3f641` to `c2666a4` within this file. |
| [Office saves](office-saves.csv) | 6 | Quick edit in Chromium with 270 keystrokes over 30 seconds. Compare whole-document snapshots with the changed XML parts in `aa35089`. Payload bytes count local draft writes. The timer measures Save to confirmation. |
| [Slow readers](realtime.csv) | 6 | Two 40-second runs for each queue and allocator setting. 1,900 readers pause for 25 seconds while 20 remain active. Resident memory includes the clients. The table reports TCP memory separately. |
| [Realtime throughput](pushes.csv) | 27 | Three runs per payload and setting with one active reader. Rates have the precision of the original run summaries, rounded to 1,000 events/s for smaller records and 100 events/s at 900 KiB. |
| [API windows](api.csv) | 216 | Four signed HTTP workloads, three concurrency levels, six configurations and three five-second measurement windows per point. Local development builds based on `d507d62`. |
| [Native libraries](libraries.csv) | 120 | File upload and save in a server-readable directory. Two builds, five links, four sizes and three trials. |
| [Encrypted files](encrypted.csv) | 144 | Paired browser transfers on four storage configurations, three links and four sizes. |
| [Cluster API](clusters.csv) | 96 | Two API listeners with S3, one PostgreSQL primary or seven FoundationDB processes. |
| [Default account bursts](bursts.csv) | 120 | Five paired trials per concurrency level across four traffic patterns. Each trial reads and verifies a 256 KiB object 128 times. |
| [Reconnects](reconnects.csv) | 396 | 36 inventory reads and 360 subscription acknowledgements across two builds and three database profiles, including warm-ups. |
| [Database recovery](recovery.csv) | 9 | Three runs per failure scenario with three API listeners and eight writers. |
| [FoundationDB metadata](capacity-foundationdb.csv) | 24 | Single-copy storage measurements with the same file, chunk, log and account shapes as PostgreSQL. |
| [PostgreSQL metadata](capacity.csv) | 24 | Three samples each for five chunk distributions, files, signed batches and accounts. Bytes include table and index space. |
| [Chunk counts](capacity-chunks.csv) | 9 | Browser observations for each file size from 1 MB to 1 GB. The 100 kB scenario assumes a single chunk. |

In **Earlier clients**, **split** rows use the signed Linux amd64 images
for Drive and a separate Sync API. Other rows use a local build of the
combined server. All of these tests use fresh on-disk Chromium profiles.
The Storage report uses earlier experiments and its own builds.
Compare times within a row.

The browser experiments time file selection to peer visibility and the
peer's download command to completion. A zero link rate means uncapped.
In **File transfers**, the NFS profile uses PostgreSQL 19 with a local
RAM-backed NFS 4.1 export. The other file profiles use SQLite. Simulated links model
bandwidth and delay on one host. Network rates use decimal megabits per
second. File sizes and storage estimates use decimal bytes. MiB, GiB
and KiB use powers of two.

The realtime measurements used release builds and SQLite on loopback.
`individual` means per-connection limits in `cce7cf4`. The `shared`
build (`0c64f7f`) also limits queued payloads to 128 MiB across
connections. `tuned` runs that same build with `MALLOC_ARENA_MAX=4`
on glibc. The report averages the two peaks and shows each run.
The throughput experiment measures event delivery independently of
Drive uploads and downloads.

In the **API** view, each plotted value is the median of three windows.
For p99 this means the median of three 99th percentiles. The 1,747,456
operations include repeated reads that can benefit from caching.
The storage comparison uses a single instance with coordination off.
The API count comparison uses coordination with one, two or four
instances on the same host. Each instance has a pool of twelve.

## Release upgrade

This study changes both services together. It measures the complete
upgrade and cannot isolate the effect of a change to one service. Both
versions ran as separate Linux amd64 containers on a Ryzen 9 9950X host
with PostgreSQL 19 and a disk-backed NFS 4.1 export served by Ganesha.
The following image indexes pin each pair.

| Build | Service | Revision | Image |
| --- | --- | --- | --- |
| Before | Drive | `9f555ee` | `ghcr.io/nutgood/drive@sha256:83e08435cab61c160aed5bdbf04f8870deb6a5d2fe248868a9ac43ef29811151` |
| Before | Sync | `3a3f641` | `ghcr.io/nutgood/sync@sha256:840f4c7b2d519488ff69257525f52fc4ff40b1a8c8148d4018f8159f6982e3b7` |
| After | Drive | `d5b6b36` | `ghcr.io/nutgood/drive@sha256:788b1e8518ca7e1a3970720bf1ea681943c2e736d6f2a34a8a79b4a0d0c4c294` |
| After | Sync | `d5b6b36` | `ghcr.io/nutgood/sync@sha256:dd3c7ddef885705d8cbd84b66b19279d3b2f03f77525c91ba3031008d8f4041d` |

Each pair used the same random inputs. Each service setup started with
a fresh database, file directory, account and two paired Chromium profiles
on disk. A [single-file run](../../../drive/tests/transfer-bench.spec.ts)
measured 1, 10, 100 and 1,000 MB in that order. The [selection run](../../../drive/tests/selection-bench.spec.ts)
used a separate installation. Each point shows the median of three trials.
The harness times selection to listing on the second device, then its
download command through saving. It verifies the saved bytes, including
each ZIP member, outside the timed download. The local save and first
feedback are separate from publication to the peer.

Only API traffic crossed the [loopback relay](../../../drive/tests/benchmark/link.ts).
The relay models shared bandwidth per direction and round-trip delay.
Home and mobile trials overlapped on independent links, with at most
two home and six mobile file runs at once. Distant, local and fiber ran
one at a time. Other tasks shared the host. These trials exclude the
public Internet, TLS, packet loss and page load time. Small differences
can come from run-to-run variation.

See [how to repeat the release comparison](../drive-transfers.md#compare-split-releases-on-postgresql-and-nfs)
and [export the measurements](#export-recorded-results).

## Hosting

The six hosting views measure different parts of a deployment. Use the
[scale guide](../../scale.md) for setup, environment variables and safety
checks. The [CSV exporter](../../../drive/demo/performance/record.py)
rejects missing or duplicate samples and emits only the columns used in the
report. Keep the raw JSONL and credentials out of published artifacts.

### Browser transfers

The two browser studies use Chromium on Linux x86-64, disk-backed browser
profiles, and a combined API and Drive server on one Ryzen 9 9950X host.
The link simulator shares its limit across connections in each direction.
It adds delay only between the browsers and Sync. Storage and database
traffic remain local to the host. Other tests shared the machine during
parts of the runs. In an [earlier study on `8f036ca`](https://github.com/nutgood/sync/blob/d5b6b36dbd593d7268d901f232c55eda934b29d8/docs/impl/benchmarks/encrypted.csv),
an uncapped 1 GB upload on FoundationDB took a median 18.6 s with
builds and recovery drills running and 12.7 s after stopping them.
Remeasure on the target installation.

- **Native files** compares `32b364c` with `8f036ca` on a local Linux
  directory with managed history. The earlier path sends one part at a
  time. The later path overlaps parts, adjusts to link speed, and can make
  adjacent writes durable together. Local pairs ran in alternating build
  order. Other profiles ran in groups per build. The final 1 GB mobile
  trial for the earlier build used a new browser after a test interruption.
  A native upload ends when the published file is visible in Drive. The
  test checks the file on disk and the copy saved by the browser.
- **Encrypted files** uses the [published Linux amd64 image](https://github.com/nutgood/sync/actions/runs/51738844411)
  for `d5b6b36` and two paired profiles. The image index is
  `ghcr.io/nutgood/sync-host@sha256:dc7a2e38011ddec5b88c52eb7202023998b88b6576d06dbaf15aebb1f0f500c6`.
  The configurations are SQLite with local files, PostgreSQL 19 with an NFS 4.1
  export, PostgreSQL 19 with S3, and FoundationDB 7.4.8 with S3. The NFS
  export used Ganesha with a disk-backed volume. The S3 tests used RustFS
  over TLS. These runs use one API per deployment. The FoundationDB
  deployment uses seven local processes with triple replication. The order
  of the four configurations rotates between trials. Paired browsers start
  fresh for each configuration, trial and link. Within one run the file
  sizes increase from 1 MB to 1 GB. Each new upload is unique within its
  account. Upload timing ends when the peer can open the file. The
  runner stopped between groups after 64 transfers. The export keeps
  the first complete group for each configuration, trial and link,
  excluding duplicate attempts during the restart. All 144 transfers
  include verification of the saved file.
- Feedback measures the first file card after the browser's change event.
  Local and peer times both start at selection. These intervals overlap.
  Download timing starts at the menu action and includes saving the file.
  Files over 64 MiB use a real private file handle in Chromium in place of
  the operating system's save dialog. The test verifies every block after
  the timer stops. Browser transfer rates divide the original file size
  by elapsed time, including application and protocol costs.

Run [the native library benchmark](../../../drive/tests/filesystem-bench.spec.ts)
against each combined build. For encrypted files, run
[the paired browser benchmark](../../../drive/tests/transfer-bench.spec.ts)
with local, fiber and remote links and each storage configuration.
Use fresh accounts, installation prefixes and object prefixes. Use three
trials of each size on each link.

### Signed reads and writes

**Cluster API** measures four operations at four concurrency levels with two
HTTP listeners in one test process. It uses release binaries, loopback HTTP
and a common local RustFS service over TLS. PostgreSQL 19 uses a single
primary with twelve connections per API. FoundationDB 7.4.8 uses seven
processes with triple replication on the same host. The redundancy levels
differ. Each point is the median of three four-second windows, including
drain time. Reported latency percentiles are medians of the window
percentiles. The harness raises request limits to 50,000 to isolate
system throughput and verifies response contents. Both servers use
`3b26424`. On reads, clients compare the log record or downloaded chunk
against the original. After the write windows, each user reads the latest
record and, for uploads, the latest file back from the other API.

**File steps** shows the median of the three trial means for a single
256 KiB file. A client generates random bytes and a 512-byte manifest,
reserves space, sends both objects together, registers the chunk list and
commits a signed change. Each client timer includes its request and reply.
The server records the wait for a slot, metadata preparation, parallel
S3 writes and publication **within** the send step. These intervals
exclude some work such as reading the body. The four download timers
cover one session lookup, shared rate check, access check and object
read per request. They exclude the client and response delivery.

For example, with one PostgreSQL client the send step took 94 ms,
including 74 ms writing the two objects. With 32 clients it took
342 ms, including 126 ms waiting for a slot and 160 ms writing objects.
On FoundationDB with 32 clients the shared limit check took 19 ms per
download. Increasing the request allowance for this test does not remove
that check. Compare each step independently. Summing medians or adding the
server timings to the client timings would give an incorrect total.

**One account** measures [short download bursts](../../scale.md#measure-a-default-account-burst)
on FoundationDB with the normal 50 requests per second and burst of 200.
Each 128-request trial uses one account and a warm 256 KiB object. Two
replicas alternate in the first scenario. Three others use random routing
across four APIs, with a full allowance, at 40 requests per second,
or with 64 tokens already debited. The baseline (`811bb7d`) groups callers
already waiting. The next build (`3b26424`) also prepays a small share of
the same allowance. Trial order alternates between builds. Five pairs per
case give 15,360 verified reads in total. A single rate-limit write may
cover several requests. Both builds use the same gate, authorization,
byte verification and object store.

For eight readers on four randomly selected APIs the median went from
65 to 86 reads/s with a full account and from 65 to 80 reads/s with
a prior debit. The improvement varied by routing and workload. In the
alternating four-reader test, the median read improved from 40 to 26 ms
while the 95th percentile rose from 63 to 82 ms. Compare these short
bursts with sustained loads and ordinary browser transfers before sizing
a deployment.

### Reconnecting to many spaces

**Reconnects** measures two steps separately. A space is an independent
sync log. It can contain many files.

* **List 1,000** times one authenticated HTTP request for all 1,000
  summaries. A second API instance serves the data created through the
  first. The harness verifies every ID in order. The new server batches
  the database reads. Separately, the SDK can now skip a second request
  for each unchanged space. That client saving is outside this timer.
* The other views time one WebSocket subscription per client, from
  sending to acknowledgement. All eight clients in the largest test
  subscribe to the same 1,000 spaces in ID order. Four use each API.
  The report takes the slowest client in each trial, then the median
  across five trials. Both builds verify 8,000 persisted positions.
  Login, listing, downloading changes and applying them are outside
  this timer.

[The raw data](reconnects.csv) includes trial zero for warm-up. Both
builds use the [same test code](../../../crates/fsync-server/tests/realtime/reconnect.rs)
and Rust test profile on one physical host. The two API instances run
in one process with separate stores and share a database and local
RustFS bucket. PostgreSQL 19 runs locally or behind a loopback proxy
that adds 1 ms per response. `probe_ms` is the median of 20 timed
`SELECT 1` calls through the proxy. FoundationDB 7.4.8 runs seven
processes with triple replication. No file payload moves in these tests.

The baseline (`afac453`) records 12 positions per transaction. The
new build (`62aae60`) records up to 256 and reduces the group on commit
conflicts. An intermediate build that locked rows in separate round
trips returned HTTP 503 under added latency. The final PostgreSQL
implementation acquires the ordered guards in one call and allows
independent updates for different device and space pairs.

Listing 1,000 spaces took 81 ms before batching and 10 ms after on
local PostgreSQL. With 1 ms of added database latency the median fell
from 3,438 to 29 ms. On FoundationDB it fell from 167 to 26 ms.

The eight-client median fell from 1,505 to 194 ms on local PostgreSQL,
from 2,353 to 343 ms with the added latency, and from 2,587 to 350 ms
on FoundationDB. On the delayed PostgreSQL link the number of database
conflicts rose from 63 to 115 across the five trials. The count includes
background transactions on both replicas and repeats on every client
row for that trial. Count it once. All clients got acknowledgements
without resending their subscriptions.

Use fresh disposable [cluster settings](../../scale.md) and a different
database and object prefix for each run. Build the test binary in each
source tree with the same harness. For the baseline, copy
`crates/fsync-server/tests/realtime/reconnect.rs` from the measured build.
For a local PostgreSQL or FoundationDB run, use the following commands.

```sh
binary=$(cargo test --locked -p fsync-server --features foundationdb \
  --test realtime --no-run --message-format=json-render-diagnostics |
  jq -ers '.[] | select(.target.name == "realtime" and .executable != null) | .executable')
"$binary" --ignored --exact reconnect::subscribe_across_replicas --nocapture
# With fresh settings
"$binary" --ignored --exact reconnect::list_spaces_across_replicas --nocapture
```

For delayed PostgreSQL, use Python 3.11 or newer and psycopg 3. The
[loopback proxy](../../../scripts/benchmark-reconnect.py) requires an
explicit 127.0.0.1 port in the disposable PostgreSQL URL file. It
prints the measured round trip along with the test output.

```sh
python3 scripts/benchmark-reconnect.py --test-bin "$binary" --delay-ms 1
# With fresh settings
python3 scripts/benchmark-reconnect.py --test-bin "$binary" --delay-ms 1 --listing
```

The separate `reconnect::subscribe_while_appending_across_replicas`
test (`--appending` through the proxy) places a live log at index 0,
255, 256 or 999. It checks 32 signed edits issued during reconnect and
one more after the backlog drains, including sequence and exact content.

### Failure drills

**Recovery** separates a PostgreSQL synchronous promotion, a promotion
with a stalled connection, and a FoundationDB test with two stages.
First, one combined log and storage process stops. The test confirms
100 more writes and waits for replication to recover. Then it stops
all seven processes for nine seconds. The chart compares the longest
interval between acknowledgments on any writer during the relevant
phase. These are different failures. The intervals include detection,
retries and readmission.

Two API listeners accept requests from eight writers. A third reads back
the acknowledged records. The test checks one active maintenance leader
and 16 file transfers per trial. A separate FoundationDB drill restores a
native backup and matching object data into an isolated installation,
checks version progression and verifies file contents. All nine trials
verified every acknowledged write, 46,768 in total. The workloads ran
for different durations. All tests ran on one physical host and did not
exercise rack, region or storage-system loss.

### Export recorded results

Keep each set of raw files in a separate directory. For the account
comparison, run `signed_account_reads` once per build per pair for each
`FSYNC_BENCH_ACCOUNT_MODE` with `FSYNC_BENCH_TRIALS=1`. Number the files
from 1 to 5 for each mode in trial order.
For the other studies, keep the trial numbers emitted by the harness.

```sh
record=drive/demo/performance/record.py
python3 "$record" libraries runs/native/after/*.jsonl \
    --before runs/native/before/*.jsonl > libraries.csv
python3 "$record" encrypted runs/encrypted/*.jsonl > encrypted.csv
python3 "$record" split-transfers runs/transfer-*-after.jsonl \
    --before runs/transfer-*-before.jsonl > split-transfers.csv
python3 "$record" split-selections runs/selection-*-after.jsonl \
    --before runs/selection-*-before.jsonl > split-selections.csv
python3 "$record" clusters runs/clusters/*.jsonl > clusters.csv
python3 "$record" bursts runs/bursts/after/*.jsonl \
    --before runs/bursts/before/*.jsonl > bursts.csv
python3 "$record" recovery runs/recovery/*.json > recovery.csv
# Bash expands these in the required order for each build.
python3 "$record" reconnects runs/after/{subscribe,list}-{postgres,delayed,fdb}.log \
    --before runs/before/{subscribe,list}-{postgres,delayed,fdb}.log > reconnects.csv
```

## Sync clients

For a separate comparison of signed uploads and encrypted browser transfers
on SQLite and PostgreSQL 19, see the [local file storage study](file-storage/README.md).
Its CSVs are independent of the SDK report.

The **SDK** report uses [clients.csv](clients.csv), the
[destination study](destinations.csv), [browser exports](exports.csv)
and [API builds](servers.csv).
Select a cell or row label to see
both medians and expand the method to see every trial. Negative percentages
mean the second configuration took less time. The API and both browsers ran on one
Linux x86-64 host with a Ryzen 9 9950X. Several runs shared the machine.
These results measure the tested client paths. Real mobile radios, packet
loss, remote object stores and load from other tenants need separate tests.

Across 1,494 browser trials, **all 140 comparable SDK medians met the 10%
slowdown limit**. The SDK finished sooner in 66 of 99 uploads and 35 of 41
comparable downloads. The largest slowdown was a 100 MB upload on
PostgreSQL and S3 with the earlier API. It took 4,105.5 ms with the
installed SDK and 3,762 ms with Drive (+9.13%). The separate browser export
study met the limit in all 24 comparisons. The limit applies to each
median. Individual transfers can take longer.

The other 58 download medians do not show parity. For 1 and 10 MB files
Drive used the browser download manager and for 24 files it built one ZIP.
The SDK wrote separate files to browser storage. The SDK finished sooner in
47 of them, one was equal and the rest were within 10%, but Drive's extra
work can hide a slower SDK. The report and the current
[comparison command](../transfers.md#measure-the-browser-client) show these
downloads without counting them.

The comparable medians cover the same transfers, but the timers stop at
different points. A Drive upload ends when the file appears in its list,
which the test checks every 20 ms. An SDK upload ends in a `space.watch`
callback, with no interface to draw. A Drive download starts at the menu and
ends when a check every 30 ms finds the whole file. An SDK download covers
only the call that saves it. These extra steps lengthen Drive's times, so they can
hide a small SDK slowdown in short transfers. 23 of the 99 Drive upload
medians were below one second. As a guide, taking 20 ms off every Drive
upload median would put 1 of the 99 over the limit, and 50 ms would put 11
over. The added time was not measured. It matters little in transfers of
many seconds.

| View | Rows | Comparison |
| --- | ---: | --- |
| Installed | 474 | `browser` compares Drive with a clean app that installed `@fsync/browser` from the release archive at `f1521f9` and bundled it with Vite. |
| Static | 474 | `static` compares Drive with the same app importing the ES module directly from the static ZIP at `f1521f9`. |
| Current API | 474 | `host` repeats all six profiles with the installed SDK and Drive using the API and web host from `535a83d`. |
| Slow links | 72 | `links` compares the installed app and Drive. Three runs per client and file size at each fixed rate and 12 per client across a bandwidth drop. |
| Exports | 288 | `exports.csv` compares both clients using the browser download manager. Twelve pairs per browser and workload. |
| API builds | 160 | `servers.csv` compares two API binaries with the same web host. Each run used a new database and object prefix. |
| Rust | 50 | `native` compares `10c5d6c` and `8a63f3d` in release mode over loopback HTTP. Five fresh device pairs per client and workload, alternating order. |
| SQLite | 54 | `attachments` compares one SQL transaction with a separate immutable blob referenced in a row. Three runs per method and size on local, fiber and distant links. |
| Cache | 36 | `reads` compares intermediate browser builds before and after overlapping verification and cache replacement. Six runs per size and build. |
| Batches | 20 | `batches` measures grouped durable acknowledgements for 24 files. Five runs per link and build. |
| Destinations | 96 | `destinations.csv` measures the cost of setting up and saving to different output streams with the same SDK. |

### Browser comparisons

The [sample app](../../../crates/fsync-web/example/files.ts) at `3ba67a1`
imports only the public Sync SDK. Drive and the SDK packages were built
at `f1521f9`. Rebuilding from the example revision produced identical
package archives. Each app and its API have separate origins.
Installed, Static and Slow links used the
earlier API release `3a3f641` and web host `9f555ee`. Current API used
release builds from the source at `535a83d`. Within each comparison
the apps used the same server binaries and file inputs. Each trial
measures a transfer between two disk-backed Chromium profiles. The
24-file case starts a fresh pair every time. Single-file trials use
unique files and can reuse the device pair for
several transfers. The scripts verify all saved bytes after stopping the
timers. Drive saves selections as ZIPs. The SDK saves separate files.

| Profile | Mbps up / down | Round trip | File trials per size | 24-file trials |
| --- | ---: | ---: | ---: | ---: |
| Local | Uncapped | Loopback | 12 | 16 |
| Fiber | 1,000 / 1,000 | 10 ms | 12 | 16 |
| Home | 50 / 250 | 40 ms | 3 | 3 |
| Distant | 200 / 200 | 150 ms | 3 | 3 |
| Mobile | 10 / 40 | 90 ms | 3 | 3 |
| Fiber with S3 | 1,000 / 1,000 | 10 ms | 12 | 16 |

Counts are per client. Each trial uses one 1, 10, 100 or 1,000 MB file
or 24 files of 64 kB. The first five profiles use SQLite and local files.
The last uses a disposable PostgreSQL 19 database and a separate RustFS
bucket prefix for each installation. The relay shares each configured
rate across an app's connections. Some device pairs ran concurrently
on independent simulated links. The local save can take longer
when several large transfers start at once.

The target is a median SDK time at most 1.10 times the matching Drive
median. Check uploads and downloads separately for each profile and
payload. That gives 60 medians per deployment on the earlier API
and another 60 for Current API. In each set of 60, 42 are comparable and 18
are downloads that the apps saved differently. The report uses
unrounded measurements. The [reproduction guide](../transfers.md#measure-the-browser-client)
covers the runner, settings and comparison command.

The separate **Slow links** study has 18 more medians, of which 14 are
comparable. Both clients transferred 1, 10, 100 and 1,000 MB files with
2 Mbps up, 20 Mbps down and 80 ms round trips (`limited`), and with 100 Mbps up, 3 Mbps down and 100 ms
round trips (`narrow`). A 200 MB file started on fiber. After 70 MB of
download traffic the link switched to `narrow` for 100 seconds and back
to fiber without closing the sockets. The profile `fiber-narrow-fiber`
records the starting bandwidth and delay in the CSV. All three cases
used SQLite and local files. The six 1 GB transfers on each slow
profile ran concurrently on independently throttled connections.

An earlier build exposed two limitations of the test. The first three
200 MB uploads on the changing link took 4.234 s in the SDK and 3.623 s
in Drive at the median. We extended that study to 12 pairs and selected
12 pairs in advance for the release test. On the earlier build the 10 MB
fiber upload on the current API also missed the target by 2.85 ms. The
release starts compiling the helper module while workers load. Concurrent
work on the host makes differences of a few milliseconds hard to interpret.

The earlier example also supplied an expired sign-in grant during three
1 GB uploads at 2 Mbps. Those runs failed before saving and have no
completion time. The [release example](../../../crates/fsync-web/example/test.ts)
uses [`fromLogin`](../transfers.md#open-a-device) to stop replaying the grant
so an enrolled device can renew the session. The release measurements
use new transfers for both clients.

### API builds

Switching to the current API reduced time to peer visibility in all
80 matched uploads. For 1 GB, the installed SDK median fell from 32.20
to 11.00 seconds and Drive fell from 29.81 to 11.00 seconds. Median
download and save times for 1 GB changed by less than 0.5% in both apps.
The sender's local save took slightly longer with the current API, by
286 ms for the SDK and 377 ms for Drive. The local and peer timers both
start at file selection.

The earlier API (`3a3f641`, Linux AMD64 release image) and the current
API (`535a83d`, local release build) both served the installed SDK app
and Drive. The web host stayed at `535a83d`. A single PostgreSQL 19
instance and RustFS bucket served one disposable installation at a time.
Both browser apps used fresh disk profiles in Chromium 158 on the fiber
profile. Each trial transferred either 24 files of 64 kB or four files
in size order from 1 MB through 1 GB. Timers and verification match
[the browser comparisons](#browser-comparisons).

Eight rounds used matching inputs. Each of the four app and API
combinations ran twice in each position. The `position` column records
the order for that workload in that round. In the first four rounds the
selection came first. The last four started with the individual files.
The comparison measures the two API binaries as built. Both the source
and the build environments differ. It cannot isolate an individual patch.

To repeat the experiment, use the [standalone benchmarks](../transfers.md#run-each-client-separately)
with a fixed `DRIVE_BENCH_WEB_BIN` and switch only `DRIVE_BIN` within
each app. Set `DRIVE_BENCH_REPEAT=1` and use `DRIVE_BENCH_FIRST` for the
round. Give each installation a fresh database and S3 prefix. Reuse
the same input directory throughout.

### Browser exports

The [optional example](../../../crates/fsync-web/example/exports/browser-download.ts)
at `dc8b1f4` exports a single file to the browser or creates one uncompressed
ZIP for a small selection. The archive dependency belongs to the example.
The SDK workers and Wasm match the other installed app. The Drive fixture
made the native save picker unavailable so both applications used the browser
download manager. We waited for the completed download, then checked its
contents. Every file in each ZIP was compared with the original.

The experiment used the Current API build on the fiber profile with SQLite
and local storage. Chromium 158 and WebKit ran with disk profiles. Playwright
Firefox 148 used temporary contexts. Each pair used the same inputs. The
apps alternated which ran first, and the browser order rotated between trials.
`browser_profile` describes local storage. `profile` names the simulated link.

This [export comparison](../transfers.md#export-to-the-browser-download-manager)
checks another 24 medians separately. It covers 1, 10 and 100 MB files
and 24 files of 64 kB. The example assembles each download in memory.
The primary tests use streaming destinations for large files.

All 24 medians met the 10% limit. Drive's times include its interface here
too. The largest slowdown was the Chromium selection upload at 1,305 ms with the example and 1,247.5 ms with Drive.
The ZIP download in that browser took 463 ms and 465 ms respectively.
On Firefox and WebKit the example saved the ZIP about 90 ms and 105 ms
sooner than Drive.

### Browser save destinations

For this [separate comparison](../transfers.md#compare-save-destinations),
the installed app used the current API on the fiber profile with SQLite and
local files. We used Firefox 161 through WebDriver BiDi with temporary
contexts and Chromium 158 with two on-disk profiles. Compare destinations
inside one browser. The drivers and profile types differ.

Each pair of trials used the same input and alternated which destination
ran first. The app saved to the origin private file system (OPFS) or to
IndexedDB with strict durability and blocks of at most 4 MB. Each of the
six trials used new profiles for the selection and a separate pair for
the single files in size order. The 1 MB file paid for opening the database.
The other two files used the open connection. The app checked and removed
each copy after timing.

`setup_and_save_ms` includes opening the database, downloading and
closing the destination. `download_ms` omits database setup. Both
include opening and closing file handles on the OPFS path.
For 24 files the median including setup fell from 8,996 to 988.5 ms
with IndexedDB in Firefox. In Chromium it rose from 516 to 886.5 ms.
Both browsers saved the 100 MB file faster with OPFS. Choose a destination
that provides the right kind of copy and measure it on the target browsers.

### Native Rust

For 1 GB the median time from upload to visibility on the second device
fell from 42.15 to 10.01 seconds. Saving that file on the second device
took 5.00 seconds, down from 17.05 seconds. The 24-file upload took
0.85 seconds, down from 6.32 seconds. Each median uses five transfers
between new replicas. Both clients and the server ran over loopback on
one host. Each revision used its own server fixture.

The sender saved a single file with `space.put` and the selection with
one `space.put_many`. The original example saved each file in sequence.
The [Rust example](../../../crates/fsync-e2e/examples/transfers.rs)
checks every output after stopping the timers.

### SQLite attachments

The application stored the same bytes in rows of up to 2 MB in one SQL
transaction or as a separate blob with a reference in a row. In the
second case the receiver fetched the blob immediately. Both paths
include saving the complete attachment.

For a 24 MB attachment over loopback the median was 2.511 seconds in
rows and 2.191 seconds with a blob. With a 150 ms round trip the two
were close. Rows took 9.480 seconds and the blob took 9.531 seconds.
Each median covers three trials. The blob path pays for two writes
but lets devices that only need the database skip the payload.
Consider which devices need the bytes and when they need them.

### Reading the samples

* `file_bytes` is per file. `local_ms` runs to a durable local save.
  `visible_ms` starts at the same action and ends when the receiver sees
  all the names. `download_ms` times the subsequent cold read and save.
  `sent_bytes` and `received_bytes` count relay traffic in those two
  phases. `sent_at_local_bytes` is the upload traffic at local save time
  when the harness recorded it.
* Native runs use the local SQLite and file fixture. The original client
  used sequential reader uploads, one flush and sequential verified saves.
  The [native example](../../../crates/fsync-e2e/examples/transfers.rs)
  uses `file_source`, `put` or `put_many`, a flush and `save_file` or
  `save_files`. It uses the default transfer workers. `commit_ms` ends
  at the sender's flush. `visible_ms` also includes the peer's refresh.
* For [attachments](../transfers.md#measure-an-attachment-in-an-application-database),
  `local_ms`, `commit_ms` and `saved_ms` run from the start through the
  local write, sender flush and receiver's completed save respectively.
  Traffic covers the entire operation. A row load can fetch the attachment
  during database refresh, so these runs have no separate download timer.
* Blank fields indicate measurements that do not apply or were not recorded.
  The timing columns overlap. Adding them together would count work twice.

## What is estimated

The [capacity model](../../../drive/demo/performance/data.ts) multiplies
the estimated counts of chunks, files, retained batches and accounts by
the median bytes per unit for each type. It uses the mean chunk count
at each file size and the unit cost for the median chunk count. The
history setting determines the fraction of files with one retained
batch. It assumes unique chunks and uniformly sized files.

The PostgreSQL samples measure relation sizes, including indexes, on
PostgreSQL 19. The FoundationDB samples measure the storage process's
reported space after loading and reading back the data using 7.4.8 with
the `ssd-2` engine. The single-copy ratios include the initial store
footprint, which contributes more per unit in small samples. The CSV
also includes empty size and growth. Capacity trials measure space,
not transaction speed.

The two databases use the same synthetic shapes. Each of three seeds
loads five chunk-reference distributions at one million data chunks
each, 500,000 file records, 500,000 retained changes and 25,000 accounts.
See the [capacity commands](../../scale.md#estimate-a-mix-of-file-sizes)
to reproduce the measurements, mix file sizes and estimate a minimum
restore rate.

The 1–30 PB scenarios extrapolate from smaller samples. They exclude
payload storage, additional database copies, backups, transaction logs
and headroom. Establish throughput, durability and operating limits
separately on the target hardware.

The [original tree measurements](../benchmarks.md), [checkpoint sizes](../drive-storage.md)
and [SQLite example](../sqlite-example.md) cover separate workloads.
