# Space transfers

Use Linux and a local filesystem. Build the [browser worker](../../../crates/fsync-web/build.sh)
with its matching wasm-bindgen CLI and the wasm32-unknown-unknown target.
Install Chromium through Playwright or set `DRIVE_BROWSER_PATH`. Keep the
output path new and set aside several hours for the full run.

```sh
cargo build --locked --release -p drive -p drive-web
./crates/fsync-web/build.sh --drive
(cd drive && npm ci && npm run build:admin && npm run build:drive)
python3 scripts/benchmark-space-storage.py /tmp/drive-smoke
python3 scripts/benchmark-space-storage.py /tmp/drive-full --full --trials 3
```

For an alternating comparison, place the baseline release binaries
`drive` and `drive-web` and their matching `dist-drive/` assets in a separate
directory. Run both versions on the same machine under the same load.

```sh
python3 scripts/benchmark-space-storage.py /tmp/drive-paired --all-sizes \
  --trials 6 --compare /tmp/baseline
```

This measures every file size and the batch on the uncapped link. Each
layout and privacy setting uses both builds back to back. The baseline
goes first in odd trials and second in even trials. The runner validates
both series before writing `before.csv` and `transfers.csv`. Compare the
same trial, network, layout, confidentiality and byte count in both files.
Use `--full` in place of `--all-sizes` to include the shaped links.

After an interruption, repeat the command with `--resume`, the same builds,
link profiles and trial count. The runner checks each saved measurement and
runs only the missing combinations. It rejects incomplete lines, duplicate
measurements, unexpected files and directories with a finished CSV.

The short run has eight verified measurements. Each full trial has 100.
For each layout and confidentiality mode the runner starts disposable Sync
and Drive processes on different loopback origins. Two Chromium profiles
share an account. Single files have 1, 10, 100 or 1,000 decimal MB. Each
batch is 24 files of 64,000 bytes. The four combinations use the same
source bytes in a trial. The run order reverses on even trials.

| Link | Upload Mbps | Download Mbps | Round trip ms |
| --- | ---: | ---: | ---: |
| Local | Uncapped | Uncapped | 0 added |
| Fiber | 1,000 | 1,000 | 10 |
| Remote | 200 | 200 | 150 |
| Home | 50 | 250 | 40 |
| Mobile | 10 | 40 | 90 |

The [relay](../../../drive/tests/benchmark/link.ts) shares each direction's
budget across connections and adds delay. It does not simulate packet
loss, congestion control or a real carrier. SQLite metadata and all
objects live on the test host. These rates describe browser transfers.
Use the [storage matrix](../../space-storage.md#conformance-results) to
check other database and volume combinations.

## Reading transfers.csv

* `feedbackMs` runs from the browser file selection event to the first
  visible preparation or open control for a single file. `localMs` runs
  from the start of the action until the sender lists every uploaded file.
* `uploadMs` ends when the peer lists the selection. `peerMBps` divides
  the original byte count by that elapsed time. This includes preparation,
  commit and notification latency. `sent` counts relay bytes on upload.
* `downloadMs` and `saveMBps` cover a cold peer save to disk. Large
  transfers use a browser file handle in private storage. The batch saves
  one ZIP. Every sample requires matching content after the timed save.
  `received` counts relay bytes on download.
* `publishedMs` measures elapsed time from file selection until the native
  directory contains the complete set. The runner polls every 50 ms,
  independently of peer visibility. After the save it verifies plaintext
  files against the input or checks opaque names and container headers.
  The desktop demo also opens the protected bytes using the SDK.
* `storageRatio` divides additional immutable object bytes plus native
  file bytes by input bytes. It excludes database rows, filesystem block
  rounding, provider replicas, temporary staging and local caches. Compare
  like workloads. Native layout retains both immutable history and the
  external representation. A ratio near two for a new large file reflects
  those two copies.

Keep the JSONL files for each trial. The exporter rejects missing, repeated
or incomplete samples before creating a CSV. The benchmark never needs a
deployment account, existing mount or bucket.

## Native folder timings

[Raw samples](native-folders.csv) use a disposable plaintext home on Linux
with local disk and SQLite, in the optimized Rust test profile. Run the
following checks from the repository root.

```sh
FSYNC_TEST_BATCH_FILES=100 cargo test --locked -p fsync-e2e --test e2e -- \
  --exact storage::native_batch --ignored --nocapture
cargo test --locked -p fsync-e2e --test e2e -- \
  --exact storage::native_selection_export --nocapture
```

The import study alternates individual and grouped registrations with
10, 100 and 250 existing files of 4,096 bytes. It records the first import
and a second unchanged scan separately. The publication study interleaves
six runs each with a client cache, direct reads, and concurrent direct
reads. Each uploads 23 files of 64,000 bytes and one empty file. The second
timer starts after the client flush. Median publication fell from 2.21 s
with caching to 0.94 s with concurrent direct reads. Rerunning the checks
on the current code measures the grouped import and concurrent publication
paths. These local timings exclude any WAN delay.
