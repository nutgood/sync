# Encrypted Drive transfers

For new applications, see [Sync transfers](transfers.md) and the
[standalone browser benchmark](transfers.md#measure-the-browser-client).
The [release upgrade](benchmarks/README.md#release-upgrade) compares
two pairs of published images on PostgreSQL 19 and NFS. You can
[run it on a test export](#compare-split-releases-on-postgresql-and-nfs).
The measurements below describe the **Earlier clients** view of the report.

On a simulated gigabit link with Drive and Sync on **separate origins**,
a 1 GB file appeared on the other device in **10.412 seconds**, down
from 37.340. Saving it there took **8.509 seconds**, down from 11.848.
The new client showed the name in 5 ms and could open the file locally
after 7.425 seconds. Wait for the local save before closing the last tab.

The combined host took 9.245 seconds to upload and 8.340 seconds to
download in a separate comparison. These are local measurements.
An Internet route, storage service and gateway can all add time.

The [interactive report](benchmarks/README.md) has file sizes from 1 MB
to 1 GB, small file selections and separate storage experiments.

## Browser transfers with on-disk profiles

These measurements compare browser builds from [3a3f641](https://github.com/nutgood/sync/commit/3a3f641f15a9ad6375444d45cc7116cb652255e4)
and [9f555ee](https://github.com/nutgood/sync/commit/9f555eeb69c2641c8a2250636ca17226c1f5a54d).
Each comparison kept the API fixed and used SQLite and local files.

- **Separate origins** used the signed Linux AMD64 Drive binaries and
  assets from each release and the signed `3a3f641` API. Only the API
  traffic crossed the simulated link. The browsers loaded Drive before timing.
- **Combined host** used locally compiled browser clients on the same
  origin as the API. The server came from `8aeb4e6`, which changed only
  the browser client from `3a3f641`.

Compare builds within a row. The two deployments differ in both topology
and build environment. The table shows median seconds for three transfers
of 1,000,000,000 bytes. Upload starts at file selection and ends when the
other device lists the file. Download includes saving it.

| Link (up/down and RTT) | Upload before | Upload after | Download before | Download after |
| --- | ---: | ---: | ---: | ---: |
| Fiber · separate origins · 1000/1000 Mbps · 10 ms | 37.340 | 10.412 | 11.848 | 8.509 |
| Distant · separate origins · 200/200 Mbps · 150 ms | 75.339 | 50.076 | 42.852 | 43.677 |
| Uncapped | 28.087 | 7.123 | 4.797 | 3.053 |
| Fiber · 1000/1000 Mbps · 10 ms | 34.738 | 9.245 | 10.940 | 8.340 |
| Home · 50/250 Mbps · 40 ms | 192.236 | 163.428 | 32.955 | 32.877 |
| Distant · 200/200 Mbps · 150 ms | 73.379 | 43.480 | 41.044 | 41.296 |
| Mobile · 10/40 Mbps · 90 ms | 870.772 | 817.876 | 203.099 | 203.252 |

On the distant link, the median 1 GB download took 0.825 seconds longer
on separate origins and 0.252 seconds longer on the combined host.
At 200 Mbps, moving 1 GB of payload alone takes 40 seconds. See the
[additional trials](#additional-distant-link-trials) for the variation.

At 1,000 Mbps it takes 8 seconds to carry the plaintext bytes alone.
The sender previously waited until local preparation finished. It now
uploads durable groups while the browser prepares the rest. By the time
the browser finished the local save on fiber, it had sent a median of
734 MB on separate origins and 728 MB on the combined host, including
overhead. The final signed change still requires the complete upload.

The [file samples](benchmarks/streaming.csv) separate the first page
update (`feedback_ms`, measured from the input change), local availability
(`local_ms`), peer visibility (`upload_ms`) and the cold save
(`download_ms`). First feedback records the DOM change, so actual display
also depends on the next frame. `sent_at_local_bytes` counts all outgoing
link traffic by the time the local entry is available.

### Many small files

For [24 different 64 kB files](benchmarks/selections.csv) the peer had to
list every name. The download timer ran from **Download selected** to
the completed ZIP. The [test](../../drive/tests/selection-bench.spec.ts)
then unpacked the archive and compared every member with its source.

| Link | Upload before | Upload after | ZIP before | ZIP after |
| --- | ---: | ---: | ---: | ---: |
| Fiber · separate origins | 9.254 s | 0.834 s | 3.280 s | 0.982 s |
| Distant · separate origins | 58.529 s | 3.927 s | 16.062 s | 3.237 s |
| Uncapped | 5.609 s | 0.704 s | 1.992 s | 0.806 s |
| Fiber | 8.767 s | 0.701 s | 2.271 s | 0.783 s |
| Home | 13.228 s | 1.274 s | 3.287 s | 1.015 s |
| Distant | 32.606 s | 2.305 s | 8.696 s | 2.024 s |
| Mobile | 23.782 s | 2.932 s | 6.207 s | 1.499 s |

The sender groups small files in the same folder into one signed change.
The receiver can read up to six ZIP members concurrently. On separate
origins with 150 ms of round-trip delay, the receiving browser listed
the entire selection about 55 seconds sooner with the new client.

### Additional distant link trials

To check the small change in download time, we repeated the separate
origin test with three new 1 GB files on the 200 Mbps, 150 ms link.
Each pair used the same bytes, one build at a time. Each trial started
with fresh profiles. We changed the order of the builds between pairs.
The table shows elapsed seconds. The graphs use only the original trials.

| Pair | First build | Upload before | Upload after | Download before | Download after |
| --- | --- | ---: | ---: | ---: | ---: |
| 4 | 9f555ee | 70.347 | 50.154 | 42.605 | 43.945 |
| 5 | 3a3f641 | 69.169 | 49.525 | 42.620 | 44.133 |
| 6 | 9f555ee | 72.364 | 50.239 | 43.830 | 43.759 |
| Median | | 70.347 | 50.154 | 42.620 | 43.945 |

In this follow-up, the new client reduced the median upload time by
20.193 seconds. The median download took 1.325 seconds longer (3.1%).
Two pairs had slower downloads and one was almost unchanged. The test
does not isolate which client change accounts for the difference.

### Storage and verification

- The [device fixture](../../drive/tests/benchmark/devices.ts) starts
  two independent Chromium processes with fresh on-disk profiles. Private
  contexts can keep IndexedDB in memory and hide the cost of durable writes.
- The browser stores existing encrypted objects directly, verifies them
  on reads and keeps keys, metadata and drafts protected. Strict IndexedDB
  transactions cover groups of objects. Old records remain readable.
- Bounded workers scan, encrypt and verify groups on capable devices.
  Serial fallbacks use the same bytes and the same verification rules.
  Transfer windows adapt to observed speed. At 3 Mbps downstream, separate
  48 MB and 72 MB checks took 130.864 and 195.086 seconds and passed the
  same content checks. At 2 Mbps upstream, a 24 MB upload took 101.610 seconds.

### Changing link speed

In two [slowdown tests](../../drive/tests/transfer-bench.spec.ts), the
receiver started downloading 200 MB at 1 Gbps. After 70 MB the link
dropped to 3 Mbps for 100 seconds, then returned to 1 Gbps. Downloads
completed in 111.318 and 110.056 seconds. Every block matched the source.
The receiver can retry unverified data after a timeout. It received
202.6 and 214.6 MB in the two runs, including retries and protocol overhead.

Some benchmark processes were interrupted outside the browser. The
affected 1 GB samples were rerun with the same inputs. An earlier
development build had a separate, unexplained partial save on mobile.
This comparison uses only the two release revisions linked above.

## Earlier storage comparison

The earlier experiment compared `7bfbf49` with `c3b9a2c` and included a
PostgreSQL and NFS configuration. Its browser contexts and instrumentation
differ from the on-disk study above. Compare builds within each experiment.

Median seconds for a 1,000,000,000-byte file. A lower time is faster.
Upload includes local preparation. Download includes saving on the peer.

| Link (up/down and RTT) | Upload before | Upload after | Download before | Download after |
| --- | ---: | ---: | ---: | ---: |
| Local disk | 90.163 | 12.841 | 10.719 | 5.784 |
| Fiber · 1000/1000 Mbps · 10 ms | 94.524 | 16.650 | 18.332 | 12.474 |
| Home · 50/250 Mbps · 40 ms | 258.140 | 171.677 | 47.541 | 33.159 |
| Distant · 200/200 Mbps · 150 ms | 142.043 | 50.426 | 71.104 | 41.336 |
| Mobile · 10/40 Mbps · 90 ms | 901.522 | 848.529 | 224.868 | 203.100 |
| PostgreSQL + NFS | 60.133 | 11.396 | 10.120 | 5.827 |

[Raw timings](benchmarks/transfers.csv) cover 1, 10, 100 and 1000 MB,
three trials per build and profile. The local profile took 54.644 seconds
before and 6.643 seconds after to show the staged 1 GB file on the
sender. Times for small files are sensitive to browser scheduling and fixed UI costs.

### Changes in the earlier builds

- Browser helpers scan bounded slices in parallel. The writer consumes
  results in order. The serial path works when workers are unavailable.
  Both paths use the same chunk boundaries and encrypted file format.
- The sender pipelines bounded batches and adjusts their size to observed
  throughput. Only a contiguous acknowledged prefix can advance the
  durable cursor. The receiver prefetches encrypted objects, then verifies
  and writes them in order. Interrupted downloads abort the destination.
- File storage stages durable writes in batches. Reads of independent
  ranges can overlap. A single large sequential download no longer
  displaces smaller entries from the ordinary cache. Its budget is
  128 MiB, or 8 MiB for workers without storage estimates. Explicit
  offline copies have their own budget.

## Method

The [Playwright test](../../drive/tests/transfer-bench.spec.ts) registers a
disposable user and pairs two isolated Chromium profiles per scenario.
A sweep reuses that pair across sizes and trials. Retries and isolated
runs start a fresh pair. Both builds use the same incompressible input
for a given size and trial. No production account or user file is involved.

1. Start the clock at file selection. Record `local_ms` when the sender
   can open the file, then `upload_ms` when the peer lists it.
2. Start a new clock at the peer's download menu. Record `download_ms`
   when the browser finishes the save. Above 64 MiB the harness replaces
   only the native save dialog with a writable file in the browser's
   origin-private file system. Smaller downloads use the normal download
   manager.
3. After timing, compare the size and SHA-256 digest of every 4 MB block.
   Reject a run if either direction moved fewer bytes than the original
   file. Byte counts include framing, encryption, metadata and concurrent
   control traffic. A zero rate in an input column means uncapped.

The [loopback relay](../../drive/tests/benchmark/link.ts) shares each
direction's bandwidth across all connections, including WebSockets,
and adds half the round-trip delay each way. This isolates link speed
and latency. It does not simulate packet loss, radio conditions, TCP
congestion, TLS or an Internet route. Each run used release builds on
one Ryzen 9 9950X host with 186 GiB of memory, Btrfs and Chromium
158.0.8127.107. Some trials overlapped, so CPU and disk contention can
affect the results.

The earlier storage comparison used SQLite and local files for the
first five profiles. The last used
PostgreSQL 19 with a hard-mounted, root-squashed NFSv4.1 export on the
same host. Its backing store was RAM. It measures that integration's
overhead only. Benchmark the actual storage and gateway before capacity
planning.

Those two earlier builds used the same debugger settings. Interrupted
runs and an incomplete save caused by a menu scrolling out of view
were repeated.

## Reproduce

Use Node 24, an installed Chromium browser and enough free space for
the input set, the host, two profiles and downloads. From the repository
root, build a release server and browser bundle. Start with one small
trial to check the tools. A full sweep on the slowest link takes about
an hour per build. Each command appends to its own JSON Lines file.

```sh
./drive.sh build
cargo build --locked --release -p drive -p drive-web
export DRIVE_BIN="${CARGO_TARGET_DIR:-$PWD/target}/release/drive"
export DRIVE_BIN="$(realpath "$DRIVE_BIN")"
export DRIVE_TRANSFER_BENCH=1
export DRIVE_BENCH_FILES="$(mktemp -d)"
export DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/results.jsonl"
cd drive
npx playwright install chromium
DRIVE_BENCH_NETWORKS=local DRIVE_BENCH_MB=1 \
  npm test -- --workers=1 tests/transfer-bench.spec.ts
export DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/sweep.jsonl"
DRIVE_BENCH_REPEAT=3 DRIVE_BENCH_NETWORKS=local,fiber,home,remote,mobile \
  DRIVE_BENCH_MB=1,10,100,1000 \
  npm test -- --workers=1 tests/transfer-bench.spec.ts
DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/selections.jsonl" \
  DRIVE_SELECTION_BENCH=1 DRIVE_BENCH_REPEAT=3 \
  npm test -- --workers=1 tests/selection-bench.spec.ts
DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/slowdown.jsonl" \
  DRIVE_BENCH_SLOWDOWN=1 DRIVE_BENCH_NETWORKS=fiber DRIVE_BENCH_MB=200 \
  DRIVE_BENCH_REPEAT=2 npm test -- --workers=1 tests/transfer-bench.spec.ts
```

Set `DRIVE_BROWSER_PATH` to use a particular Chromium executable.
The on-disk comparison used the default browser instrumentation.
For the earlier setup use `DRIVE_BENCH_PROFILE=temporary` and
`NODE_OPTIONS="--require=$PWD/tests/benchmark/lean-cdp.cjs"`.
The optional [Node hook](../../drive/tests/benchmark/lean-cdp.cjs)
limits Chromium's debug event POST body copies in the pinned Playwright
build. Confirm the log reports the one-byte instrumentation limit on
both builds. It leaves the installed packages and HTTP payloads unchanged.

For a comparison, keep the same test harness and input directory. Point
`DRIVE_BIN` and `DRIVE_BENCH_WEB` at the other build's absolute server
and web directory paths and choose a fresh report path. For the Drive study,
keep the server fixed and switch only the web bundle. To repeat a single
file at a specific trial number, use `DRIVE_BENCH_FIRST` with
`DRIVE_BENCH_REPEAT=1`.

For PostgreSQL and NFS, run one profile and trial at a time with
`DRIVE_BENCH_NFS=1`,
`DRIVE_BENCH_DATABASE_FILE` pointing to a private connection URL file for
an **empty disposable database** and `DRIVE_BENCH_DATA_ROOT` pointing
to a writable directory on the test mount. The harness removes its
temporary storage directory on exit. Discard that database after each
independent host run. Remove the input directory when finished.

### Separate Drive and Sync origins

For a split deployment, build the separate web binary and assets. In the
same shell, from `drive`, run the following commands. The test starts a
local Drive site and a local API. Only requests to Sync cross the simulated
link, including WebSockets and cross-origin checks. Both devices have
already loaded the UI when timing begins.

```sh
npm run build:admin
npm run build:drive
export DRIVE_BENCH_WEB_BIN="$(dirname "$DRIVE_BIN")/drive-web"
export DRIVE_BENCH_WEB="$PWD/dist-drive"
DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/split.jsonl" \
  DRIVE_BENCH_NETWORKS=fiber,remote DRIVE_BENCH_REPEAT=3 \
  DRIVE_BENCH_MB=1,10,100,1000 \
  npm test -- --workers=1 tests/transfer-bench.spec.ts
DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/split-selections.jsonl" \
  DRIVE_SELECTION_BENCH=1 DRIVE_BENCH_NETWORKS=fiber,remote DRIVE_BENCH_REPEAT=3 \
  npm test -- --workers=1 tests/selection-bench.spec.ts
unset DRIVE_BENCH_WEB_BIN DRIVE_BENCH_WEB
```

To isolate the client change, keep the API binary and test inputs fixed. Switch the
web binary and its corresponding asset directory together. The JSON lines
include `deployment` so results from different configurations stay distinct.

### Compare split releases on PostgreSQL and NFS

Use [the release runner](../../scripts/benchmark-drive.py) on Linux with
Python 3.11+, Node 24 and a local Docker Engine that supports volume
subpaths. It starts its own PostgreSQL 19 container on loopback. Use an
existing Docker volume backed by a **disposable NFS test export**.
The invoking UID needs permission to create and remove directories there.
Keep production data and services on a separate export. The setup and
cleanup containers mount the whole test volume. Each API receives just
the new directory for its installation. Drive receives neither the volume
nor the database connection file.

From the repository root, replace `drive-test-nfs` with the test volume's
name. Set `DRIVE_BROWSER_PATH` to an installed Chromium binary to skip
the browser installation.

```sh
(cd drive && npm ci && npx playwright install chromium)
python3 scripts/benchmark-drive.py --volume drive-test-nfs --out check
```

Open `check/comparison.html`. Both pairs upload and download a 1 MB file
and a selection of 24 small files on the local link. The offline report
shows both times, individual trials and the image digests. Choose a new
output directory for each run.

```sh
python3 scripts/benchmark-drive.py --volume drive-test-nfs --out runs --full
```

The full run takes several hours. It schedules each transfer separately,
alternates the order of the releases and reuses the same inputs within
each pair. The published [release study](benchmarks/README.md#release-upgrade)
ran some slow links concurrently. Use the measured variation between
trials when comparing results. In addition to the HTML, image references
and individual JSONL logs, a full run writes `split-transfers.csv` and
`split-selections.csv`. Keep the raw logs private.

The defaults match the four published image indexes in the study.
To compare other builds, pass `--before-sync`, `--before-drive`,
`--after-sync` and `--after-drive` with the corresponding
[verified image references](../../deploy/images/README.md#pin-verified-images).
The runner accepts digest pins from the project repositories. It pulls
missing images and leaves them in the local cache. It removes the
temporary database and test directories on normal exit.
