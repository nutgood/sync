# Capacity and load testing

Use a disposable installation. The tests create real credentials, metadata and objects, and some tests advance a clock or delete records. Never use an existing account, production database, live mount or a prefix shared with another run. One successful load test cannot qualify a deployment for a specific capacity or availability target.

## Start with a workload

Record the distribution of **bytes and counts** by file size. Sample both new files and replacements. Count distinct encrypted chunks per owner, how many spaces reference each chunk, edges per manifest, retained versions, signed log entries, peak concurrent devices and daily churn. Record payloads and metadata separately. Deduplication, inline objects, sharing and the time between checkpoints all affect the ratio.

For each file-size class, multiply the number of retained files by its measured average chunk count. Add the observed manifest, log and account costs once at their respective cardinalities. Use bytes throughout, including when distinguishing decimal MB from MiB. Include these additional costs.

- History, staging, temporary reservations, idempotency replies, retention and deletion queues.
- PostgreSQL indexes, growth between vacuums, WAL, maintenance space, standby copies and backups. Check [per-relation limits and partition skew](postgresql.md#size-the-metadata-tables).
- FoundationDB storage replication, recovery space, transaction logs, queues, operational free space and independent backups. Track the busiest storage processes separately from aggregate capacity.
- Ciphertext, padding, manifest objects, old generations awaiting collection, bucket version retention, replication or parity and off-site copies.
- Restore bandwidth and the space and time to restore into an isolated destination. Rehearse recovery of matching database and storage snapshots.

A useful lower bound for steady cleanup throughput is retired objects per day divided by 86,400. A backlog can only shrink when successful deletion outpaces new retirements. Measure the object store itself including recovery from transient failures. The metadata retirement worker and the physical deletion worker do different jobs.

## Estimate a mix of file sizes

Use `scripts/plan-capacity.py` from the repository root with Python 3. It reads the [recorded metadata samples](impl/benchmarks/README.md#what-is-estimated) and aggregate counts. It needs no credentials, database connection or access to your files. This example models 30 PB split between 27 million media files and three billion smaller files.

```sh
python3 scripts/plan-capacity.py --files 1GB=27000000 --files 1MB=3000000000 \
  --accounts 300000 --pg-partitions 4 --restore-hours 48
```

The JSON result projects 29.1 billion objects including manifests, 88 TB for a single copy of PostgreSQL metadata or 56.7 TB for a single copy in FoundationDB. A 48-hour full restore to empty storage would require at least 174 GB/s of payload throughput and roughly 168,000 objects/s on average. This assumes perfect concurrency and excludes metadata work, overhead and retries. Test the restore path before committing to a recovery time.

- Use `--files` once per size in your histogram. Sizes are decimal, from 100 kB through 1 GB. Count retained versions as separate files. The model assumes distinct encrypted chunks and one manifest object per file. Native server-readable libraries have a different catalog and storage layout.
- Set `--retained-batches` to your signed log count after compaction. The default is one per file. Accounts default to one per 100 GB. The `--copies` multiplier applies only to metadata. The restore rates cover one copy.
- `uniform_partition_lower_bound` checks the largest estimated PostgreSQL relation and the number of out-of-line values against the [PostgreSQL 19 limits](https://www.postgresql.org/docs/19/limits.html). It assumes even key distribution and full utilization, so use this as a lower bound for the model. Real layouts need headroom. The example's four partitions illustrate the input. Only powers of two up to 256 are supported.
- `--largest-space-batches` checks whether one space would exhaust the identifier range on its own. Signed batch keys for that space share a prefix. More partitions cannot separate them. With the sample payloads on PostgreSQL 19, one batch used one out-of-line value and an account used five. Compression and record shape matter. Validate the actual [partition sizes and locks](postgresql.md#size-the-metadata-tables).
- At 30 PB of 100 kB files, retaining one batch per file alone implies 300 billion out-of-line values. The uniform lower bound is already 70 partitions. Revisit checkpoint frequency, skew, failure recovery and the choice of backend well before this point.

For a single file size and immediate estimates at 1–30 PB, choose **Capacity** in the [offline report](impl/benchmarks/README.md). The sample measurements show storage cost per record. Neither tool establishes that a specific deployment can serve that workload.

## Measure PostgreSQL space

The sample uses the real PostgreSQL map and counter definitions in a temporary, randomly named schema. It generates synthetic binary keys and opaque values with sizes measured from Drive uploads. It does not read application data or write bucket objects. Use a dedicated UTF-8 database with schema creation rights. Provide its connection URI in a private file readable by the test user.

```sh
export FSYNC_TEST_DATABASE_URL_FILE=/private/benchmark-uri
python3 -m venv "$HOME/.cache/sync-bench"
"$HOME/.cache/sync-bench/bin/python" -m pip install 'psycopg[binary]>=3.2,<4'
"$HOME/.cache/sync-bench/bin/python" scripts/benchmark-metadata.py \
    --chunks 1000000 --files 500000 --accounts 25000 \
    --owners 1000 --fanout 776 --output sizes.json
```

The output separates heap, primary indexes, TOAST, auxiliary storage and logical bytes. The fields are in bytes. Each sample starts from empty tables with the indexes already present. Samples are collected after vacuum and analyze. The script drops only its own schema on normal exit. Allow several GB of temporary database space and additional WAL. A killed process may leave a `syncsize_*` schema behind.

| Sample | What one unit includes |
| --- | --- |
| `leaf` | One new data chunk, one owner and one space, one manifest edge, both directions of reachability and reference counters. |
| `file` | One separate manifest object, its references, one new file version, device batch and log head. |
| `log` | One retained signed batch with one file operation. Model this independently because checkpoints can allow truncation. |
| `account` | Representative durable rows for one personal account, two devices and one space. Shared namespace rows are approximated per user. |

Set a count to zero to skip that sample. Change `--fanout` to the observed number of data chunks per manifest, `--owners` to vary locality and `--seed` to repeat with new keys. The payload bytes are reused within a sample. Do not infer WAL, compression or write throughput from this generator. Its fresh indexes exclude long-term fragmentation and the fixed guard table, and it does not model raw application databases, old versions, repeated edges or a nonuniform tenant distribution. Recheck your actual relations over time.

For a separate comparison of PostgreSQL commit, notification and snapshot costs, install `pgbench` 17 or newer and run `$HOME/.cache/sync-bench/bin/python scripts/benchmark-postgres.py --clients 1 8 32 --seconds 5 --trials 3 --output commits.json`. It requires a new output file. The harness uses synthetic transactions on its own test tables. WAL and synchronous standby settings affect the result.

## Measure FoundationDB space

Use the same row shapes as the PostgreSQL test above. Install `fdbcli`, `fdbserver` and the [native client](foundationdb.md#before-starting) for the same release. The command builds the Rust adapter, creates a fresh single-process database on loopback for **each shape** and removes the isolated directories as it exits. It does not need database or bucket credentials. Reserve at least 8 GiB of memory for the process plus room for the test binary and temporary files.

```sh
python3 scripts/benchmark-metadata.py --backend foundationdb --cache-mib 2048 \
  --chunks 1000000 --files 500000 --accounts 25000 --owners 1000 \
  --fanout 776 --seed drive-sample-1 --output fdb-1-776.json
```

The harness uses deterministic keys, distinct synthetic values of the measured widths and the production key and value encoders. Each batch fences retries with its first row. A final scan checks the number of records and key and value bytes per table. The sampler waits for the storage server’s durable version to reach the readback point before recording its `kvstore_used_bytes`. Compare `encoded`, `storage_after.used` and `growth` separately. An empty store already occupies space, so subtracting its size can undercount page use. Filesystem allocation is reported separately. Process logs, database replication, backups, real-world growth and the bucket are outside this measure.

For shorter tests lower the counts. Keep samples large enough to dominate fixed storage overhead. To reproduce the locality series, repeat with `--fanout` 1, 2, 6 and 78, setting `--files 0 --accounts 0` on those runs. Repeat for `drive-sample-2` and `drive-sample-3` with fresh output paths. Never use the elapsed times as a database throughput comparison. They include client-side generation, different write paths and validation.

## Measure API operations

The [local file storage comparison](impl/benchmarks/file-storage/README.md)
shows how concurrency changes server throughput and how those gains compare
with time to transfer a file between two browsers.

Start with a loopback SQLite run. The report file must be new.

```sh
FSYNC_BENCH_OUTPUT="$PWD/sqlite.jsonl" \
  cargo test --locked --release -p fsync-server --test scale \
  -- --ignored --exact signed_api_load --nocapture
```

The benchmark authenticates each client and checks signed commits, log freshness and complete downloaded bytes. Users run sequential request streams concurrently. Cluster runs alternate requests between independent listeners and pools in one test process. There is no load balancer or TLS gateway. Request limits allow high rates and periodic workers are off. For rate limiting, failover and a real process boundary use the [replica tests](replicas.md) too.

| Variable | Default and meaning |
| --- | --- |
| `FSYNC_BENCH_STORE` | `sqlite` with local files, `postgres` with local files, `s3` or `cluster` with PostgreSQL and S3, `foundationdb` or `foundationdb-cluster` with FoundationDB and S3. |
| `FSYNC_BENCH_REPLICAS` | 1. Only `cluster` and `foundationdb-cluster` allow more, up to 32. |
| `FSYNC_BENCH_CLIENTS` | `1,8,32` simultaneous users in successive runs. |
| `FSYNC_BENCH_SECONDS`, `FSYNC_BENCH_TRIALS` | Five seconds per workload and three trials. Latency includes outstanding requests that finish after the time window. |
| `FSYNC_BENCH_WORK` | `append,read,upload,download`. Use a subset to focus a test, or `mixed` for alternating upload and download clients with at least two users. The mixed test reports the directions separately. Use `inline,commit-inline,append,commit-append` for small writes. |
| `FSYNC_BENCH_BYTES`, `FSYNC_BENCH_CHUNKS` | 262144 bytes in one data chunk. Each upload also has a 512-byte manifest, a reservation, edge registration and a signed commit. |
| `FSYNC_BENCH_POOL`, `FSYNC_BENCH_PARTITIONS` | 12 database connections per instance and automatic layout detection. Set a partition count for an empty PostgreSQL database. |

For FoundationDB, export `FSYNC_TEST_FDB_CLUSTER_FILE` pointing to a disposable cluster and set `FSYNC_TEST_FDB_PREFIX` to a fresh 16-digit hex prefix for every run. In the example below use `FSYNC_BENCH_STORE=foundationdb-cluster`, omit the PostgreSQL variables and add `--features foundationdb` to `cargo test`. Keep the test bucket settings and unique object prefix. Discard the database and objects together after each run.

Use `FSYNC_TEST_DATABASE_URL_FILE` and, if needed, `FSYNC_TEST_DATABASE_CA_FILE` for PostgreSQL. Add a disposable bucket, private key files or workload identity, region and unique prefix via the [object storage settings](object-storage.md#checks), replacing `FSYNC_S3_` with `FSYNC_TEST_S3_`. With the test credentials exported, run two instances together.

```sh
FSYNC_BENCH_OUTPUT="$PWD/two.jsonl" FSYNC_BENCH_STORE=cluster \
  FSYNC_BENCH_REPLICAS=2 FSYNC_TEST_S3_PREFIX="bench/$(date +%s)-$$" \
  cargo test --locked --release -p fsync-server --test scale \
  -- --ignored --exact signed_api_load --nocapture
```

The API test uses opaque random bytes. Repeated downloads read the most recent upload and may be hot in cache. It measures server throughput separately from browser encryption, chunking, rendering and local storage. Inspect the trial count, completed operations, elapsed time, median, p95 and p99 and the before/after database counters per replica. A high median throughput can hide occasional stalls. Report outliers and failures, including aborted trials. The `stages` snapshots in each row expose cumulative microseconds and counts for each [API stage](monitoring.md#read-the-measurements) by replica. Subtract counters for the same stage at the start of a window from those at the end. Divide the total elapsed difference by the total operation count difference across all replicas to get mean time per attempt.


The JSONL fields `pool_per_replica` and `requested_partitions` record the requested SQL settings. A null partition count means automatic detection. The client retains up to 1 GiB of test data, plus request buffers and the server's working set. A sustained upload run can create many times that amount in the bucket. The test deliberately leaves remote storage in place for inspection.

### Compare small writes

Set `FSYNC_BENCH_WORK=inline,commit-inline,append,commit-append` for the command above. The first two workloads each create a new file. The test client signs three operations and sends one 512-byte manifest with no separate data parts. The manifest holds random bytes. The first workload sends four requests to reserve space, upload the manifest, register its empty list of parts and append the change. The second sends one request to `/commit`.

The other two workloads send the same kind of change to the log without a file. Both send one request. The first uses `/log`. The second uses `/commit` and makes sure that the reply contains the signed record and the expected log head. After each timed run of the new workloads, the test reads back the last log record and any inline file for each user.

The server test includes the time to sign each change and save it to disk. For a test that also measures encryption, the browser and the requests that follow a save, see [small writes](impl/small-writes.md).

### Measure a default account burst

The throughput test above sets rate and burst limits to 50,000. Measure ordinary FoundationDB download behavior separately with two API listeners, one account, default request limits and the same disposable S3 settings. Use a fresh, unused installation prefix each time.

```sh
FSYNC_TEST_FDB_PREFIX="$(openssl rand -hex 8)" \
  FSYNC_TEST_S3_PREFIX="account-reads/$(date +%s)-$$" \
  FSYNC_BENCH_OUTPUT="$PWD/account-reads.jsonl" \
  cargo test --locked --release -p fsync-server --features foundationdb --test scale \
  -- --ignored --exact signed_account_reads --nocapture
```

Each trial reads a warm object 128 times, first with one reader, then four and eight. Each group uses a fresh account, alternates API listeners, and verifies every byte before recording the sample. The default body size is 256 KiB. Override `FSYNC_BENCH_BYTES` and `FSYNC_BENCH_TRIALS` to change the workload. The burst starts well inside the 200-request allowance. Its throughput can exceed the sustained 50 requests per second.

Compare `traffic_commits / n`, `prepaid_grants / n`, `mean_budget_ms` and `p95_ms`. The first two measures are independent because a single debit can also cover multiple queued requests. The test does not cover share links, browser encryption or a remote network.

Use `FSYNC_BENCH_ACCOUNT_MODE` to vary routing and initial demand.

| Mode | Setup |
| --- | --- |
| `alternate` | Two API listeners, alternating on every request. This is the default. |
| `random` | Four APIs, with reproducible pseudorandom routing per reader. |
| `steady` | Four APIs with the same random routing. Schedule one request every 25 ms across all readers, up to 40 per second on average. |
| `busy` | Four APIs with random routing. First debit 64 tokens from the account, leaving at most 136 available at the time of the debit. |

Only the timed reads enter the counters. For steady traffic, check elapsed time as well as per-request latency. A late reader can fall behind its target and catch up on the next request.

### Test partition lock capacity

Use a disposable, dedicated PostgreSQL instance. Set the [lock budget](postgresql.md#size-the-metadata-tables) before starting the database and leave enough free sessions for all readers plus monitoring and administration. Point `FSYNC_TEST_DATABASE_URL_FILE` at a fresh database. This test probes 64 keys in each metadata table, runs ordered scans and holds each transaction until every reader has finished its queries or the 20-second deadline expires.

```sh
FSYNC_TEST_DATABASE_PARTITIONS=256 FSYNC_BENCH_READERS=96 \
  cargo test --locked --release -p fsync-server --test partition_locks \
  -- --ignored --nocapture --test-threads=1
```

Match the test count to the intended maximum number of concurrent database sessions across all API processes. One run accepts 1–128 readers. Repeat with realistic maintenance traffic and check the PostgreSQL logs for lock table exhaustion.

### Contention and maintenance

Run each command with a **new** database URI file and, when it uses objects, a fresh prefix. For example, to check whole-tree sharing while unrelated clients keep reading, use the cluster test environment from above.

```sh
FSYNC_BENCH_OUTPUT="$PWD/mounts.jsonl" \
  cargo test --release --locked -p fsync-server --test http_spaces \
  -- --ignored --exact mounted_tree_isolation --nocapture
```

Substitute the test binary and case below. The first five use a fresh `FSYNC_BENCH_OUTPUT` path. The maintenance tests print timings and transaction counts to the terminal.

| Binary | Case | Storage and workload |
| --- | --- | --- |
| `isolation` | `tenant_isolation` | PostgreSQL. Exercise a busy owner, a large manifest and reused links alongside unrelated writes. |
| `isolation` | `concurrent_manifest_reuse` | PostgreSQL. Time simultaneous first links to retained data in independent spaces. Set `FSYNC_BENCH_WRITERS` (1–64, default 32) and `FSYNC_BENCH_EDGES` (1–5,000, default 5,000). Reserve 12 connections for each group of up to eight writers. |
| `http_spaces` | `mounted_tree_isolation` | PostgreSQL and S3. Compare idle, small and large mounts across two instances. |
| `garbage_collection` | `retired_chunks_under_load` | PostgreSQL and S3. Time metadata retirement for `FSYNC_BENCH_CHUNKS` (100000) and `FSYNC_BENCH_OWNERS` (32) alongside unrelated work. |
| `object_deletion` | `delete_retired_objects` | PostgreSQL and S3. Actually write, retire, delete and check `FSYNC_BENCH_OBJECTS` (4097) small objects. Verify a live object survives. |
| `maintenance` | `postgres_maintenance_at_scale` | PostgreSQL. Compare initial, idle and active retention and truncation passes. |
| `maintenance` | `sqlite_maintenance_at_scale` | Same on local SQLite. |

Start small with `FSYNC_BENCH_SPACES=10000 FSYNC_BENCH_ACTIVE=100` for maintenance. Defaults are one million spaces and one thousand subsequently active spaces. Idle passes after indexing cost much less than a first pass or an audit. Include both when scheduling. Simulate the real database round trip, synchronous standby and object request latency. Fast disposable filesystems can estimate the cost of the code while hiding the cost of durable writes.

### Measure idle subscriptions

On Linux, run the hub test alone so unrelated tests do not change the memory readings.

```sh
for pairs in 1000 5000 10000 25000 50000; do
    HUB_BENCH_TOPICS=$pairs cargo test --locked --release -p fsync-server \
        --lib hub_idle_memory -- --ignored --nocapture --test-threads=1
done
```

Each round creates one subscription per unique space, adds one per unique account and drops both sets. Compare the change in resident memory (KiB) over process startup at each step. The first round measures a cold allocator. Later rounds include memory it kept for reuse. The number of topics should return to zero immediately. Use several fresh processes per size.

These numbers exclude sockets, TLS, forwarding tasks and messages in flight. For deployment sizing, also measure a real client workload with slow readers, active edits and reconnects. Track the peak per API and check that it can handle the remaining clients during a rollout.

## Measure Drive in a browser

For two separate origins using published Drive and Sync images, see
[the PostgreSQL and NFS release comparison](impl/drive-transfers.md#compare-split-releases-on-postgresql-and-nfs).
The runner creates the test database and writes an offline report.

Install the [local build prerequisites](../drive/INSTALL.md#host-prerequisites-and-commands), then run a first pair of transfers. The benchmark creates and pairs two independent browser profiles. It only runs with the opt-in variable set.

```sh
./drive.sh build
cd drive
npx playwright install chromium
DRIVE_TRANSFER_BENCH=1 DRIVE_BENCH_NETWORKS=local DRIVE_BENCH_MB=1,10 \
  DRIVE_BENCH_REPORT="$PWD/transfers.jsonl" \
  npm test -- tests/transfer-bench.spec.ts --workers=1
```

Use `DRIVE_BENCH_MB=1,10,100,1000` for decimal MB, `DRIVE_BENCH_REPEAT=3` for three trials, and one or more comma-separated network names. The relay shares a bandwidth budget across sockets in each direction and applies a propagation delay. It does not simulate congestion control, packet loss, jitter, a TLS gateway or browser throttling.

| Network | Upload Mbit/s | Download Mbit/s | Round trip ms |
| --- | ---: | ---: | ---: |
| local | Uncapped | Uncapped | No added delay |
| fiber | 1000 | 1000 | 10 |
| home | 50 | 250 | 40 |
| remote | 200 | 200 | 150 |
| mobile | 10 | 40 | 90 |

The default server uses temporary SQLite and local files. For PostgreSQL, set `DRIVE_BENCH_DATABASE_FILE` to a **fresh** database URI file and, if needed, `DRIVE_TEST_DATABASE_CA_FILE`. Select one network per run because each profile registers a new test installation. Use `DRIVE_BENCH_DATA_ROOT` for a fresh external file directory or `DRIVE_BENCH_S3=1` with the disposable `FSYNC_TEST_S3_*` configuration above. Supply absolute paths. Set `DRIVE_BIN` if the release server is outside the standard Cargo target directory.

Set `DRIVE_BENCH_NFS=1` with the PostgreSQL URI and an NFS data root to have the server require a real mount. For FoundationDB, build Drive with `cargo build --locked --release -p drive --features foundationdb`. Select one network and set both `DRIVE_BENCH_FDB=1` and `DRIVE_BENCH_S3=1`. Supply the test bucket configuration, an absolute `FSYNC_TEST_FDB_CLUSTER_FILE` and a **new** `FSYNC_TEST_FDB_PREFIX` of 16 hex digits. Omit the PostgreSQL URL and external directory. Allocate a unique bucket prefix for every installation. Keys and objects on external stores remain there after the browser exits.

The JSONL report appends one row per completed trial. `localMs` ends when the original browser shows the file and `uploadMs` when the paired browser sees it, both measured from file selection. `downloadMs` runs from choosing download through saving the complete file. Each saved block is verified against the original after timing. The receiving client has no payload cached. Server, OS and bucket caches may still be warm. `sent` and `received` count all bytes relayed in the measured direction including protocol overhead. Keep the generated files private, remove the test installation when finished, and never publish test credentials or traces with live headers.

## Test a primary failure under load

The [promotion drill](../scripts/test-postgres-failover.py) runs on a **local** Docker engine. It creates its own private network, PostgreSQL 19 primary, synchronous streaming standby and RustFS test bucket. It uses random credentials, loopback ports and a temporary directory. No production settings are required. The script forcibly stops **only its own primary**, verifies it has stopped, then [promotes the standby](https://www.postgresql.org/docs/19/app-pg-ctl.html). Containers and their disposable storage are removed on exit.

Install Python 3.10 or later, boto3 and the Rust workspace toolchain. From the repository root, run both modes, using new output paths.

```sh
python3 -m venv /tmp/sync-drill-env
/tmp/sync-drill-env/bin/python -m pip install boto3
/tmp/sync-drill-env/bin/python scripts/test-postgres-failover.py --output immediate.json
/tmp/sync-drill-env/bin/python scripts/test-postgres-failover.py --stall --partitions 256 --output stalled.json
```

Eight signed HTTP clients alternate between two independently admitted servers. The drill stores each acknowledged batch outside PostgreSQL and replays an ambiguous append with its original device sequence. It exercises the actual worker election and checks for a single leader after recovery. A third API opens the paired storage during resumed traffic. A fresh and a recovered server both read back the log and compare every measured batch. Clients also verify files created before and after promotion.

- `--stall` holds the old TCP sockets open without delivering responses. New connections can reach only the new primary after promotion.
- `promotion_ms` includes fencing the old primary. `both_readmitted_ms` starts when the first API observes the loss. `new_replica_ms` measures opening the third API through successful discovery. The intervals can overlap. Use `longest_ack_gap_ms` for the longest observed client write interruption.
- `retries_by_status` counts responses retried by the test, with zero for a two-second client timeout. The drill uses a short, fixed retry delay to measure recovery. Follow the normal retry guidance in applications.
- Require `verified == acknowledged`, zero `acks_before_readmission`, one leader and no incorrect file bytes. Repeat on representative hardware. The disposable standby runs alone after promotion. The drill excludes standby replacement, regional loss, object service failure and backup restoration. Also test your actual routing layer and cluster manager before deployment.

### Check file safety when replication stalls

```sh
python3 scripts/test-postgres-failover.py --files --output files.json
python3 scripts/test-postgres-failover.py --files-restart --output restart.json
python3 scripts/test-postgres-failover.py --files-switch --output switch.json
```

These tests use temporary PostgreSQL containers and local files. They need no object service or extra Python packages. Each test checks the chunk inventory, registers a manifest and compares all 50,000 downloaded bytes. Repeat with `--partitions 256` for the largest metadata layout. Rehearse storage and network outages separately on an isolated copy of your own NFS setup.

- `--files` pauses the synchronous standby between a file write and publication. It confirms an [IPC SyncRep wait](https://www.postgresql.org/docs/19/monitoring-stats.html), waits past the 65-second driver deadline and runs cleanup with an earlier deletion of the same chunk queued. The upload must report temporary unavailability and the file must remain in place. Another 32 signed requests must return 503 with only the original transaction waiting for replication.
- `--files-restart` replicates a staged upload, stops the standby and interrupts expiry while the primary is waiting for replication. After a primary restart, the expiry is visible only on the primary. Cleanup must keep the file while the new deletion record awaits replication. The test stops the primary, promotes the standby and reads back the upload.
- `--files-switch` holds a read open on the original database and routes fresh connections to a separate logical copy. The server must regain admission, discard the old read and keep a republished file through cleanup. Only disposable databases participate. Never operate two writable primaries during a real failover.

## Decide whether to expand

Use the [Prometheus queries](monitoring.md#read-the-measurements) during the same workload on every replica. Compare server response time with the separate browser measurements. A single file can involve several chunk requests and a log commit.

Repeat with a long-lived database at the anticipated key distribution and with the slowest storage tier. Track first-byte and complete transfer times, p95 and p99 request latency, throughput, retries, quota and spool rejections, session revocations, maintenance age, database and object errors, WAL and standby lag. Check the busiest account separately. An extra API server cannot fix a saturated database, disk or bucket.

Keep headroom for a node loss and for backup or restore. Run during a planned primary switchover, verify that clients resume and that acknowledged writes remain readable, then restore a matched backup in isolation and repeat the content checks. Record the observed recovery time and the oldest recoverable point. One primary, one maintenance leader, the metadata layout and the selected object store all impose independent limits. A capacity estimate alone supplies no evidence of acceptable recovery time or throughput at that size.
