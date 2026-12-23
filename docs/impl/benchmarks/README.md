# Performance samples

The [offline report](../../../drive/demo/performance/Performance.svelte)
reads eight CSV files in this directory. It works directly from disk, with
no Sync account or network connection. From the project root, run these
commands with Node 24 and npm.

```sh
cd drive
npm ci
npm run report
```

Open `dist/sync-performance.html` at the repository root. Select **Profiles**
to compare links at one file size. Select **File sizes** to see elapsed
times and effective rates on a single link. Expand the timing details for
the individual runs. **CSV** saves the data for the current view. The
capacity page also links to the chunk samples.

Install Chromium with `./node_modules/.bin/playwright install chromium`
or set `DRIVE_BROWSER_PATH` to an existing Chromium executable. From
`drive`, run `npm run report:check` to exercise the offline report and
compare the exported CSV data with the sources. Run `npm run report:pdf`
for a 15-page summary at `dist/sync-performance.pdf`.

## What was measured

These are local experiments from December 2026. Each comparison uses
its own builds and workload. Results describe those runs. Each card has
its own scale. Small differences can reflect variation between runs.

| Data | Samples | Interpretation |
| --- | ---: | --- |
| [File transfers](transfers.csv) | 144 | Two paired Chromium profiles, four sizes, six link and storage setups, two builds and three trials. See [timing and reproduction](../drive-transfers.md). |
| [Object transfers](object-transfers.csv) | 72 | Same browser measurements on three links with PostgreSQL 19, a synchronous standby and RustFS on NVMe. Compare `3a3f641` to `c2666a4` within this file. |
| [Office saves](office-saves.csv) | 6 | Quick edit in Chromium with 270 keystrokes over 30 seconds. Compare whole-document snapshots with the changed XML parts in `aa35089`. Payload bytes count local draft writes. The timer measures Save to confirmation. |
| [Slow readers](realtime.csv) | 6 | Two 40-second runs for each queue and allocator setting. 1,900 readers pause for 25 seconds while 20 remain active. Resident memory includes the clients. The table reports TCP memory separately. |
| [Realtime throughput](pushes.csv) | 27 | Three runs per payload and setting with one active reader. Rates have the precision of the original run summaries, rounded to 1,000 events/s for smaller records and 100 events/s at 900 KiB. |
| [API windows](api.csv) | 216 | Four signed HTTP workloads, three concurrency levels, six configurations and three five-second measurement windows per point. Local development builds based on `d507d62`. |
| [PostgreSQL metadata](capacity.csv) | 24 | Three samples each for five chunk distributions, files, signed batches and accounts. Bytes include table and index space. |
| [Chunk counts](capacity-chunks.csv) | 9 | Browser observations for each file size from 1 MB to 1 GB. The 100 kB scenario assumes a single chunk. |

The browser experiments time file selection to peer visibility and the
peer's download command to completion. A zero link rate means uncapped.
The NFS profile uses PostgreSQL 19 with a local RAM-backed NFS 4.1
export. The other file profiles use SQLite. Simulated links model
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

For API comparisons, each plotted value is the median of three windows.
For p99 this means the median of three 99th percentiles. The 1,747,456
operations include repeated reads that can benefit from caching.
The storage comparison uses a single instance with coordination off.
The API count comparison uses coordination with one, two or four
instances on the same host. Each instance has a pool of twelve.

## What is estimated

The [capacity model](../../../drive/demo/performance/data.ts) multiplies
the estimated counts of chunks, files, retained batches and accounts by
the median bytes per unit for each type. It uses the mean chunk count
at each file size and the unit cost for the median chunk count. The
history setting determines the fraction of files with one retained
batch. It assumes unique chunks and uniformly sized files.

The 1–30 PB scenarios extrapolate from smaller samples. They exclude
payload storage, additional database copies, backups, transaction logs
and headroom. Establish throughput, durability and operating limits
separately on the target hardware.

The [original tree measurements](../benchmarks.md), [checkpoint sizes](../drive-storage.md)
and [SQLite example](../sqlite-example.md) cover separate workloads.
