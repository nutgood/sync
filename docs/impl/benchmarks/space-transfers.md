# Space transfers

## Recorded browser results

The [three-trial run](space-transfers.csv) contains 300 verified saves with
the release build at `37e7088`. The [earlier run](space-baseline.csv) contains
one sample per case at `e711eea`. Measurements from separate runs can vary
with host load. Treat their differences as leads to investigate. The
alternating comparison below controls for run order.

A 1 GB managed E2EE file reached a second local browser in a median of
10.71 s and saved in 3.16 s. The sender listed it in 10.36 s. The median
first indication of progress was 5 ms across 240 single-file transfers.
On the 50 Mbps home uplink, all four combinations took between 164.9 and
166.6 s to reach the peer.

| Local 1 GB median | To peer | Cold save | Native publication | Stored / input |
| --- | ---: | ---: | ---: | ---: |
| Managed E2EE | 93.4 MB/s | 317 MB/s | — | 1.013× |
| Managed plaintext | 95.5 MB/s | 390 MB/s | — | 1.013× |
| Native E2EE | 93.1 MB/s | 302 MB/s | 12.07 s | 2.026× |
| Native plaintext | 94.8 MB/s | 336 MB/s | 11.86 s | 2.014× |

To see each profile, run `npm run report:spaces` in the Drive directory
and open `dist/sync-spaces.html` at the repository root. Switch between
time and throughput to see medians and the full range. The CSV includes
the measurements used to calculate each bar.

## What changed in paired runs

Two comparisons each ran six pairs per case with the earlier build first in
odd trials and second in even trials. The charts pair rows by network,
layout, confidentiality, payload and trial. Times are medians across runs.
Each percentage is the median of `(later / earlier − 1) × 100` over the
matched pairs. The ratio of two medians can differ. These small samples
show variation on one host under load. They do not establish a guaranteed
throughput or a statistically significant difference.

### Local pairs

Compare [before](space-paired-before.csv) at `e711eea` with
[after](space-paired.csv) at `37e7088`. This study includes grouped uploads
and concurrent native publication. Of 24 pairs uploading a 24-file
selection, 23 reached the other device sooner. The median change was
−16.3%. For the 1 GB file it was +0.4%, within the observed variation.

For native plaintext storage, the median time to a complete local directory
fell from 3.73 s to 1.33 s for 24 files and from 15.79 s to 12.48 s for
1 GB. All six pairs improved for each. The native encrypted results varied
more, with four improvements in each case.

Saving the 24-file ZIP took 4.8% to 9.0% longer across the four modes in
this comparison. That led to the separate grouped download experiment.

### ZIP saves

Compare [individual reads](space-zip-before.csv) at `37e7088` with
[grouped reads](space-zip.csv) at `057cbe9`. Both builds ran the same
test harness. `singleReads` and `groupedReads` count HTTP requests from
the worker during the timed save, including manifest fetches. One
grouped request can fetch several containers. The earlier build issued
48 reads per selection. The later build issued a median of four over
120 selections. Every saved member was checked against the input bytes.

| Link | Earlier median | Later median | Time change | Faster pairs | Later reads |
| --- | ---: | ---: | ---: | ---: | ---: |
| Local | 433.5 ms | 425 ms | −1.4% | 15 of 24 | 8 |
| Fiber | 540 ms | 317.5 ms | −42.0% | 24 of 24 | 4 |
| Home | 905.5 ms | 495.5 ms | −45.8% | 24 of 24 | 4 |
| Remote | 2,804.5 ms | 968 ms | −65.7% | 24 of 24 | 4 |
| Mobile | 1,837.5 ms | 965 ms | −47.8% | 24 of 24 | 4 |

The largest benefit was on the 150 ms round trip. On the unshaped link,
local scheduling and ZIP assembly account for more of the time.
Host load differed between experiments. Compare the two builds within
each experiment. Later changes to tab transfers, interactive reads and
retry handling are outside these recorded samples.

## Reproduce the browser runs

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
For the ZIP study use the current harness with both archived releases,
pointing `--compare` to the earlier release for that experiment.

```sh
python3 scripts/benchmark-space-storage.py /tmp/drive-zip --full --selection-only \
  --trials 6 --compare /tmp/individual-reads
```

`--compare` needs an even number of trials.

After an interruption, repeat the command with `--resume`. The runner checks
each saved measurement and runs only the missing combinations. `study.json`
in the output directory holds the input seed, the arguments, the browser path
and version, and SHA-256 hashes of both builds, their web assets and the test
harness. The runner clears inherited `NODE_OPTIONS`, recreates the inputs from
the seed and refuses to resume if any recorded setting differs. Older
studies without a browser version need a new output directory.

The runner measures private copies of the builds, so you can rebuild
during a run. It also rejects a directory without `study.json`, incomplete
lines, duplicate measurements, unexpected files and directories with a
finished CSV. Keep `study.json` with the CSV.

The short run has eight verified measurements. Each full trial has 100.
For each layout and confidentiality mode the runner starts disposable Sync
and Drive processes on different loopback origins. Two Chromium profiles
share an account. Single files have 1, 10, 100 or 1,000 decimal MB. Each
batch is 24 files of 64,000 bytes. The four combinations use the same
source bytes in a trial. The run order reverses on even trials.
The published samples predate `study.json`. In those runs a resumed trial
would have generated new random files of the same sizes and could have used
another build. The CSV files do not record whether a trial was resumed.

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

Files next to each other share one commit, but every new folder needs its
own. Set `FSYNC_TEST_BATCH_FOLDERS` to add that many folders with one file
each to the import. Set `TMPDIR` to a directory in memory to leave out
the time the disk takes to make each commit durable.
