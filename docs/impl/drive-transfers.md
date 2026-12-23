# Encrypted Drive transfers

Drive displays the name while it prepares the file. It uploads durable
groups of encrypted objects during preparation. The other browser lists
the file once the sender publishes a signed change. Measure the initial
page update, the local save, visibility on the other device and its
download separately.

## Earlier one-gigabyte measurements

The table covers the earlier storage changes in `c3b9a2c`. The current
browser overlaps more work and uses on-disk profiles by default.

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
three trials per build and profile. The local profile took 54.644 seconds before and 6.643 seconds
to show the staged 1 GB file on the sender. Timings for small files are
sensitive to browser scheduling and fixed UI costs.

## What changed

- Browser helpers scan bounded slices in parallel. The writer consumes
  results in order. The serial path works when workers are unavailable.
  Both paths use the same chunk boundaries and encrypted file format.
- The sender pipelines bounded batches and adjusts their size to observed
  throughput. Only a contiguous acknowledged prefix can advance the
  durable cursor. The receiver prefetches encrypted objects, then verifies
  and writes them in order. Interrupted downloads abort the destination.
- File storage stages durable writes in batches. Reads of independent
  ranges can overlap. A single large sequential download no longer
  displaces smaller entries from the ordinary 128 MiB cache. Explicit
  offline copies have their own budget.

## Method

The [Playwright test](../../drive/tests/transfer-bench.spec.ts) registers a
disposable user and pairs two isolated Chromium profiles. It reuses
incompressible input files across the two builds. Each size and trial
uses distinct content. No production account or user file is involved.

1. Start the clock at file selection. Record `local_ms` when the sender
   can open the file, then `upload_ms` when the peer lists it. The current
   harness also records `feedbackMs` from the file input event until the
   name appears on the page, and `sentAtLocal` for the traffic already sent
   when the local save finishes.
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

The first five profiles used SQLite and local files. The last used
PostgreSQL 19 with a hard-mounted, root-squashed NFSv4.1 export on the
same host. Its backing store was RAM. It measures that integration's
overhead only. Benchmark the actual storage and gateway before capacity
planning.

The baseline used the transfer path at `7bfbf49`. The optimized build
used `c3b9a2c`, before later queue and progress UI changes. Both used the
same debugger settings. Interrupted runs and an incomplete save caused
by a menu scrolling out of view were repeated. All completed measurements
are included.

## Reproduce

Use Node 24, an installed Chromium browser and enough free space for
the input set, the host, two profiles and downloads. From the repository
root, build a release server and browser bundle. Start with one small
trial to check the tools. A full sweep on the slowest link takes about
an hour per build.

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
```

The default test starts two independent browser profiles on disk. To
reproduce the earlier measurements, use `DRIVE_BENCH_PROFILE=temporary`
and set `NODE_OPTIONS="--require=$PWD/tests/benchmark/lean-cdp.cjs"` in
the `drive` directory. Keep the profile mode and instrumentation the same
across builds.

For [selections](../../drive/tests/selection-bench.spec.ts), send 24
different 64 kB files together. The peer lists every file, builds one
ZIP and checks each member after the download timer stops. To test
recovery during a download, change the simulated link after the first
70 MB. The relay limits downloads to 3 Mbps for 100 seconds before
restoring gigabit speed. This scenario has a separate report because its
link speed changes during the test.

```sh
DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/selections.jsonl" \
  DRIVE_SELECTION_BENCH=1 DRIVE_BENCH_REPEAT=3 \
  npm test -- --workers=1 tests/selection-bench.spec.ts
DRIVE_BENCH_REPORT="$DRIVE_BENCH_FILES/slowdown.jsonl" \
  DRIVE_BENCH_SLOWDOWN=1 DRIVE_BENCH_NETWORKS=fiber DRIVE_BENCH_MB=200 \
  npm test -- --workers=1 tests/transfer-bench.spec.ts
```

Set `DRIVE_BROWSER_PATH` to use a particular Chromium executable.
The optional [Node hook](../../drive/tests/benchmark/lean-cdp.cjs)
limits Chromium's debug event POST body copies in the pinned Playwright
build. Confirm the log reports the one-byte instrumentation limit on
both builds. It leaves the installed packages and HTTP payloads unchanged.

For a comparison, keep the same test harness and input directory. Point
`DRIVE_BIN` and `DRIVE_BENCH_WEB` at the other build's absolute server and
web directory paths and choose a fresh report path. To repeat a single
trial use `DRIVE_BENCH_FIRST` with `DRIVE_BENCH_REPEAT=1`.

For PostgreSQL and NFS, run the local profile alone with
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

For a comparison, keep the API binary and test inputs fixed. Switch the
web binary and its corresponding asset directory together. The JSON lines
include `deployment` so results from different configurations stay distinct.
