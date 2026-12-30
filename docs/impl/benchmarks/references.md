# One object in many albums

On one Linux host, publishing a photo into 1,000 albums took 12.1 seconds
in the optimized build, down from 286 seconds. After the first edit, a
title change needed four requests from the writer and two from the reader,
whether the photo appeared in one album or 1,000. Joining, changing access
and catching up after deletion still cost more as the number of paths grows.

Run `npm run report:albums` in [drive](../../../drive) to explore the
[earlier](reference-baseline.csv) and [optimized](references.csv) measurements
by reader, writer, album count, elapsed time, request count and body bytes.
Choose **Sharing** to replay the [three readers’ views](../references.md#replay-the-reader-views).
**SQLite** compares [the later cursor and cleanup changes](#reusing-a-durable-cursor-and-grouping-cleanup-jobs).
The [large index](reference-index.csv) is a separate storage experiment.

## Add photos to an album that a reader already has

We started with one album that three readers had already opened. The
owner added one photo, let all three readers catch up, then added 32
more. With 10,000 photos in the album, the first addition took **102
requests with version 1 and two with either version 2 or version 3**.

| Photos before | Added | Requests, v1 | Requests, v2 or v3 | Response bytes, v1 | Response bytes, v2 or v3 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 1 | 4 | 2 | 1,063,142 | 22,846 |
| 101 | 32 | 4 | 2 | 1,392,138 | 341,559 |
| 1,000 | 1 | 12 | 2 | 10,385,654 | 22,855 |
| 1,001 | 32 | 13 | 2 | 10,723,460 | 341,661 |
| 10,000 | 1 | 102 | 2 | 103,708,256 | 22,855 |
| 10,001 | 32 | 102 | 2 | 104,037,370 | 341,685 |

Version 1 hid the old view between pages and verified every photo again.
[Versions 2 and 3](../../../PROTOCOL.md#adding-links-to-a-complete-view)
verified only the new links in a single page. Readers could keep using
the previous view until the new one was ready. The owner had already
sent the keys, so the two versions returned the same number of bytes.
Version 3 can also keep a valid view available while new photos await
their keys. A removal, a mixed edit or a batch too large for one page
can still require a fresh snapshot.

All three readers used the SDK at `396529d6`. For the first two readers
the test limited the versions advertised by the server. It checked the
version each reader sent in its first request, the final row count and
the checkpoint. Each case ran once with end-to-end encryption, SQLite
and a 1 MiB page budget, on one machine. The test added 50 ms per round
trip during catch-up. It counted the reader's calls and response bodies,
including metadata and proofs. It excluded photo contents, headers,
TLS, live notifications and the initial import. Byte counts can vary
slightly across runs.

To repeat all six changes, run this command with `FSYNC_REF_PHOTOS` set
to 100, 1000 and 10000 in turn.

```sh
FSYNC_TEST_PROFILE=e2ee FSYNC_REF_PHOTOS=1000 FSYNC_REF_RTT_MS=50 \
  cargo test --locked -p fsync-e2e --test e2e -- --ignored --exact references::scale::adding_photos --nocapture
```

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

## Reusing a durable cursor and grouping cleanup jobs

A follow-up compared [the previous build](reference-reader-before.csv)
(`2b750b8`) with [the two changes](reference-reader.csv) in `b38a64e`.
In the first study above, both library size and network delay affected
how much a reader gained from batching. Here both builds already batch.

- The reader saves the new rows and the cursor in one SQLite transaction.
  The server can use the next request to acknowledge that cursor. The
  reader still sends receipts, but no longer needs a second disk commit
  for each ordinary page. Recovering from a lost receipt took one fewer
  request in all 32 pairs, with the same number of pages after restart.
  An older server or a compaction still uses explicit retries.
- Once a signed deletion has taken effect, the server can process up to
  eight cleanup jobs for one library in a transaction. The cap stays at
  128 records. This test includes stale deliveries alongside the links.
  Cleanup measures physical work after access ends.

| Operation | Albums | Earlier | Later | Paired change | Faster pairs |
| --- | ---: | ---: | ---: | ---: | ---: |
| Resume, 150 ms | 1 | 710.1 ms | 538.9 ms | −23.9% | 8/8 |
| Resume, 150 ms | 10 | 763.3 ms | 574.2 ms | −24.1% | 8/8 |
| Resume, 150 ms | 100 | 1.18 s | 987.4 ms | −15.4% | 8/8 |
| Resume, 150 ms | 1,000 | 5.79 s | 5.22 s | −9.7% | 8/8 |
| Apply deletion | 1 | 96.5 ms | 66.7 ms | −34.6% | 8/8 |
| Apply deletion | 10 | 105.7 ms | 73.8 ms | −29.7% | 8/8 |
| Apply deletion | 100 | 223.9 ms | 167.6 ms | −25.1% | 8/8 |
| Apply deletion | 1,000 | 1.49 s | 1.06 s | −31.7% | 8/8 |
| Cleanup | 1 | 25.0 ms | 6.8 ms | −74.4% | 8/8 |
| Cleanup | 10 | 27.2 ms | 7.2 ms | −72.1% | 8/8 |
| Cleanup | 100 | 31.1 ms | 34.5 ms | +10.8% | 3/8 |
| Cleanup | 1,000 | 216.4 ms | 187.2 ms | −12.5% | 7/8 |

Across the six reader operations the later build took less time in 189
of 192 pairs. With 1,000 albums, reading a title change on the same host
went from 69.2 to 45.0 ms. With a simulated 150 ms round trip it went
from 374.4 to 349.9 ms. Both reads took two HTTP requests.

Cleanup used fewer transactions for all four sizes. For one and ten
albums it used one instead of four. At 100 albums it used three instead
of four but took longer in five of eight pairs. The timings overlap.
At 1,000 albums, removing 3,000 records took 24 transactions, down
from 25. These timings include checking for work between transactions.

### Small libraries against the original reader

To check the earlier small-library regression directly, we repeated
the test with the [original implementation](reference-small-before.csv)
(`6be4edf`) and [the later implementation](reference-small.csv)
(`b38a64e`). These are twelve new pairs per size. This comparison
includes intervening correctness changes, batching and receipt recovery.

| Operation | Albums | Earlier | Later | Paired change | Faster pairs |
| --- | ---: | ---: | ---: | ---: | ---: |
| Apply deletion | 1 | 69.6 ms | 70.8 ms | +0.3% | 6/12 |
| Apply deletion | 10 | 77.7 ms | 74.3 ms | −6.1% | 9/12 |
| Apply deletion | 100 | 188.9 ms | 172.8 ms | −11.4% | 8/12 |
| Cleanup | 1 | 29.5 ms | 7.0 ms | −78.9% | 12/12 |
| Cleanup | 10 | 33.9 ms | 6.9 ms | −79.5% | 12/12 |
| Cleanup | 100 | 29.3 ms | 26.7 ms | −9.1% | 7/12 |

Deletion at one album was effectively unchanged, with six faster pairs
and six slower ones. The median paired time at ten and 100 albums was
lower than in the original build. At 100 albums, cleanup changed by
−9.1% in this comparison and +10.8% against the more recent baseline.
The transaction reduction is reproducible. The time savings at this size
are too variable to promise.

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

The first study used Linux on a Ryzen 9 9950X, Rust 1.100.1, release
builds of `6be4edf` and `bf92164` and the same test source in both. Both
processes were restricted to the same eight logical CPUs. The host also
ran other work. The order of builds alternated and both builds used the
same rotating order of album counts, giving every count the first position
twice per build. With four counts this left one order unbalanced. In pairs
that started with 1 or 100 albums the earlier build always ran first, and
in pairs that started with 10 or 1,000 the later build did. Results include all 1,280 samples across the two builds.
The later large-index test used Cargo's test profile with the changes
through `2c6b0f3`.

The cursor comparison uses the same test source, host and CPU set as
the first study and twelve additional pairs for the independent small
library check. Each comparison alternates which build goes first and
rotates the order of sizes within the pair. The eight-pair cursor study has
the same imbalance as the first one. The twelve pairs with three sizes
are balanced. The current runner also swaps the builds after each full
rotation of an even number of sizes. Compare builds within each
study. CPU and disk load may differ between studies.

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
for rev in 6be4edf bf92164 2b750b8 b38a64e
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
python3 scripts/benchmark-references.py "$work/reader" --trials 8 \
  --baseline-binary "$work/2b750b8-test" --binary "$work/b38a64e-test"
python3 scripts/benchmark-references.py "$work/small" --albums 1 10 100 --trials 12 \
  --baseline-binary "$work/6be4edf-test" --binary "$work/b38a64e-test"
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
the complete exercise. The runner uses a fresh database or key prefix for
each case. The profile sets the default for new spaces. One file test
always uses encrypted spaces. The other always uses plaintext.

```sh
python3 scripts/test-references.py --foundationdb --s3 --profile e2ee --report /tmp/reference-checks.csv
python3 scripts/test-references.py --foundationdb --s3 --profile plaintext --report /tmp/reference-plaintext.csv
python3 scripts/test-postgres-failover.py --references --partitions 4
```
