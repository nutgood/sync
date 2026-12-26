# One object in many albums

On one Linux host, publishing a photo into 1,000 albums took 12.1 seconds
in the optimized build, down from 286 seconds. After the first edit, a
title change needed four requests from the writer and two from the reader,
whether the photo appeared in one album or 1,000. Joining, changing access
and catching up after deletion still cost more as the number of paths grows.

Run `npm run report:albums` in [drive](../../../drive) to explore the
[earlier](reference-baseline.csv) and [optimized](references.csv) measurements
by reader, writer, album count, elapsed time, request count and body bytes.
The [large index](reference-index.csv) is a separate storage experiment.

## Paired measurements

The [test](../../../crates/fsync-e2e/tests/e2e/references/scale.rs) uses the
Rust SDK, an in-process Sync server and a real SQLite projection on the
reader's disk. One asset has a short title, a revision and an association
with each album. A second account can see all the albums through the same
audience. The timed work is metadata and access changes. It excludes photo
pixels, sign-in, device pairing and application rendering.

These are medians for 1,000 albums. The percentage is the median of the
eight paired time changes, so it can differ from the ratio of the two
displayed medians. The final column counts pairs where the later build
took less time.

| Operation | Earlier | Optimized | Change | Earlier requests | Optimized requests | Faster pairs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Publish album, object and link rows | 286.13 s | 12.15 s | −95.9% | 9,005 | 316 | 8/8 |
| Sign a checkpoint | 164 ms | 110 ms | −18.4% | 4 | 4 | 7/8 |
| Open a verified reader snapshot | 7.19 s | 3.65 s | −46.5% | 44 | 18 | 8/8 |
| Resume after a lost acknowledgement, 150 ms | 13.82 s | 6.64 s | −52.3% | 45 | 19 | 8/8 |
| First edit after linking | 18.33 s | 1.04 s | −94.1% | 1,003 | 35 | 8/8 |
| Read that edit | 5.08 s | 119 ms | −98.0% | 28 | 2 | 8/8 |
| Edit with unchanged access | 151 ms | 81 ms | −34.4% | 4 | 4 | 8/8 |
| Read the change | 5.22 s | 108 ms | −97.9% | 28 | 2 | 8/8 |
| Edit with unchanged access, 150 ms | 749 ms | 718 ms | −6.3% | 4 | 4 | 7/8 |
| Read the change, 150 ms | 9.44 s | 430 ms | −95.5% | 28 | 2 | 8/8 |
| Delete the object | 129 ms | 82 ms | −36.3% | 3 | 3 | 8/8 |
| Apply removal at the reader | 3.33 s | 2.49 s | −20.4% | 32 | 18 | 8/8 |
| Drain cleanup work | 528 ms | 303 ms | −34.2% | 0 | 0 | 6/8 |

- **Publishing** starts when the adapter binds a populated database after
  inspection, enrollment and policy declaration. It ends after flushing
  2,001 signed changes. Committing batches and grouping deliveries cut
  total request and response bodies from 27.33 MB to 16.94 MB.
- **Reading** includes verification, applying rows and saving progress.
  The initial snapshot contained one object and 1,000 paths. A later
  title edit reused verified records and transferred about 20.9 kB,
  down from 14.38 MB. The reader still had all 1,000 associations.
- **Reconnecting** starts a replacement snapshot, interrupts its first
  acknowledgement after the SQL transaction, closes the local connection,
  reopens the file and resumes until the complete view verifies. It
  includes the work before the interruption.
- **Editing** immediately after linking distributes fresh material across
  the paths. The optimized run used 32 delivery requests. The next edit
  with the same audience required one. The published counters count HTTP
  requests, so one batch can carry many individually signed operations.
- **Deletion** commits one signed tombstone. Applying the changed policy
  on the reader transferred 3.73 MB. Background processing handled 3,000
  entries in 25 calls, with zero pending deliveries left at the end.
  Cleanup directly invokes the server worker, so it has no HTTP requests.

The 150 ms rows add 75 ms either side of a transport call. Other rows
have no artificial delay. Request and byte counts come from the
[test transport](../../../crates/fsync-e2e/src/net.rs) and exclude headers,
TLS and calls intercepted before dispatch. The test disables the background
sync loop and times each side separately. A reader's time starts when
the app asks it to follow. It excludes polling or notification delay.

## Choose a representation

These timings use the optimized build. All three paths keep the same
application rows. Only the last gives another account access through
the albums.

| Representation at 1,000 albums | Initial publish | Body bytes | Later edit | Delete source |
| --- | ---: | ---: | ---: | ---: |
| Private SQLite | 78 ms | 369 kB | 56 ms | 66 ms |
| Signed index only | 10.25 s | 15.34 MB | 93 ms | 102 ms |
| Grant access through albums | 12.15 s | 16.94 MB | 81 ms | 82 ms |

The private path initializes the database, flushes ordinary changes and
refreshes it. The reference paths start from imported local rows and
flush through a signed library. The workloads have different semantics
and fixed costs. A local join is much cheaper if every reader already
has the same rights. Use [shared references](../references.md) when
the application needs separate access paths or server-side indexing.

## Where the smaller workloads got slower

After deletion the reader checks the remaining albums, including empty
albums, and durably suspends stale state on a change of policy. The small
cases already fit in very few pages. They show a regression even though
the number of requests stayed the same. This comparison includes multiple
correctness and performance changes and cannot attribute the extra time
to a single change.

| Albums | Earlier reader median | Optimized reader median | Requests per run | Faster pairs |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 167 ms | 226 ms | 2 | 3/8 |
| 10 | 141 ms | 214 ms | 2 | 1/8 |
| 100 | 249 ms | 411 ms | 4 | 1/8 |
| 1,000 | 3,330 ms | 2,494 ms | 32 to 18 | 8/8 |

At 100 albums the worker cleanup median also rose from 38 to 71 ms.
Compare distributions before budgeting for small libraries. The timings
are sensitive to host load, local persistence and scheduling.

## Two directions through 2.1 million links

The [server workload](../../../crates/fsync-server/src/domain/references/workload.rs)
used the SQLite store on a local SSD. It generated a grid of 2,000 objects
in 1,000 collections plus two independent cases. One extra album has
50,000 members and one extra photo belongs to 50,000 albums. The table
includes signed records, the event log, receipts and lookup indexes.
The input uses synthetic aliases and readable metadata. It exercises
signing and verification, with up to nine batches being prepared and
one ordered writer committing up to 128 operations per transaction.
It bypasses account enrollment checks, HTTP, envelope delivery and client
proof verification.

The fixture wrote 103,004 setup records in 36.4 seconds and 2,100,000
links in 22 minutes 42 seconds, about 1,542 links/s. The database file was
11.98 GB after closing, including 8.39 GB of signed records. Both numbers
use decimal units. They include setup and describe this particular fixture.

| Lookup after reopening | Results | Pages | Elapsed |
| --- | ---: | ---: | ---: |
| Members of a normal album | 2,000 | 16 | 1.52 ms |
| Albums containing a normal photo | 1,000 | 8 | 0.34 ms |
| Members of the large album | 50,000 | 391 | 16.57 ms |
| Albums containing the popular photo | 50,000 | 391 | 23.32 ms |
| Count live links in the large album | 50,000 | 25 | 489.87 ms |

The first four scans read up to 128 index keys at a time. The count
also checks object and collection lifetimes. It uses the query path's
read transactions and checks up to 2,048 candidates per page, excluding
network time, session validation and cursor handling.

One 3,645-byte signed tombstone invalidated the popular photo in 52.9 ms,
including 2.8 ms to sign and verify. All 1,024 sampled paths worked before
the commit and failed afterwards, while 50,000 stale links were still
indexed. The 95th percentile of those local checks was 40.9 µs before and
44.2 µs after the commit. Removing the entries took another 11.46 seconds
in 391 nonempty transactions. The test checked the reverse index, an
affected album and another photo after cleanup. This is one storage run.
It does not establish cluster throughput, latency to a disconnected reader
or a storage guarantee at petabyte scale.

## Reproduce

The paired runs used Linux on a Ryzen 9 9950X, Rust 1.100.1, release
builds of `6be4edf` and `bf92164` and the same test source in both. Both
processes were restricted to the same eight logical CPUs. The host also
ran other work. The order of builds alternated and both builds used the
same rotating order of album counts, giving every count the first position
twice per build. Results include all 1,280 samples across the two builds.
The later large-index test used Cargo's test profile with the changes
through `2c6b0f3`. Later changes are outside the paired measurements.

For a smoke run from the repository root, use a fresh output directory.

```sh
python3 scripts/benchmark-references.py /tmp/sync-albums --albums 1 10
```

For the paired study, build each revision in a separate directory.
The two tests and the final export use disposable storage. Allow at
least 20 GB for the index alone, in addition to build artifacts.

```sh
set -eu
work=$(mktemp -d)
for rev in 6be4edf bf92164
do
  mkdir "$work/$rev"
  git archive "$rev" | tar -x -C "$work/$rev"
  (
    cd "$work/$rev"
    cargo test --locked --release --target-dir "$work/$rev/target" \
      -p fsync-e2e --test e2e --no-run \
      --message-format=json-render-diagnostics > "$work/$rev.jsonl"
    exe=$(jq -ers '.[] | select(.target.name == "e2e" and .executable != null) | .executable' \
      "$work/$rev.jsonl")
    cp "$exe" "$work/$rev-test"
  )
done
python3 scripts/benchmark-references.py "$work/measurements" --trials 8 \
  --baseline-binary "$work/6be4edf-test" --binary "$work/bf92164-test" --index
python3 scripts/test-reference-results.py
```

The [runner](../../../scripts/benchmark-references.py) writes raw JSON
lines and exports CSV after validating the workload. The index step builds
the server in the checkout where you run the script. It does not use either
of the two archived SDK test executables. To re-export a series
without rerunning the study, use `--from-jsonl` with the trial files in
order and optionally `--index-from-jsonl` with `index.jsonl`.

## Correctness across stores

The [recorded matrix](reference-conformance.csv) ran the reference suite
through `b38a64e` in fresh processes. Each of SQLite, PostgreSQL 19 and
FoundationDB 7.4.8 passed 65 cases using disk and a repeat of the two
media cases on RustFS 1.1.0. All 201 runs passed. Those cases include
encrypted and server-readable file reads across multiple paths, loss of
access, interrupted acknowledgements, a reader returning from offline
use and an owner rebuilding from a purged audience. The suite also
checks recovery after a missed receipt and restores a photo while
cleanup is pending. Timing includes test setup and cannot rank stores.

A separate [PostgreSQL drill](../../../scripts/test-postgres-failover.py)
used four partitions with three API processes. Four paginated reads resumed
on another process, including across a primary promotion and a restarted
API. All three acknowledged writes survived. The measured 1.77 seconds
includes promotion and fencing in this one test.

Use Docker, Python with boto3 and a local FoundationDB installation for
the complete exercise. Both commands start disposable services.

```sh
python3 scripts/test-references.py --foundationdb --s3 --report /tmp/reference-checks.csv
python3 scripts/test-postgres-failover.py --references --partitions 4
```
